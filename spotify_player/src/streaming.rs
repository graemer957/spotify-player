use crate::{
    client::AppClient,
    config,
    state::{IntegratedPlayerHalt, SharedState},
};
use anyhow::Context;
use librespot_connect::{ConnectConfig, Spirc};
use librespot_core::authentication::Credentials;
use librespot_core::config::DeviceType;
use librespot_core::{spotify_uri, Session, SpotifyUri};
use librespot_playback::audio_backend::Sink;
use librespot_playback::mixer::MixerConfig;
use librespot_playback::{
    audio_backend,
    config::{AudioFormat, Bitrate, PlayerConfig},
    mixer::{self, Mixer},
    player,
};
use rspotify::model::{EpisodeId, Id, PlayableId, TrackId};
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Whether the next streaming connection is the first one of the process.
///
/// Used to scope `pause_on_startup` to application startup only, so that
/// reconnecting mid-session (e.g. via `RestartIntegratedClient`) does not
/// pause an intentionally playing track.
static IS_FIRST_CONNECTION: AtomicBool = AtomicBool::new(true);

#[cfg(not(any(
    feature = "rodio-backend",
    feature = "alsa-backend",
    feature = "pulseaudio-backend",
    feature = "portaudio-backend",
    feature = "jackaudio-backend",
    feature = "rodiojack-backend",
    feature = "sdl-backend",
    feature = "gstreamer-backend"
)))]
compile_error!("Streaming feature is enabled but no audio backend has been selected. Consider adding one of the following features:
    rodio-backend,
    alsa-backend,
    pulseaudio-backend,
    portaudio-backend,
    jackaudio-backend,
    rodiojack-backend,
    sdl-backend,
    gstreamer-backend
For more information, visit https://github.com/aome510/spotify-player?tab=readme-ov-file#streaming
");

/// How many tracks in a row `librespot` may fail to load before the app stops the integrated player.
///
/// On a failed load `librespot` marks the track unavailable and loads the next one at once,
/// paused or not. When every load fails (an outage, or its own rate limiter refusing with a
/// zero-second wait) it cycles through the queue thousands of times a second, logging each skip,
/// so stopping the player is the only way to end it.
const UNAVAILABLE_STREAK_LIMIT: u32 = 5;

/// What one player event means for the run of tracks that failed to load.
#[derive(Debug, PartialEq, Eq)]
enum StreakSignal {
    /// The run just reached `UNAVAILABLE_STREAK_LIMIT`: stop the player.
    Trip,
    /// A track loaded or started playing, so any run is over.
    Reset,
    Unchanged,
}

/// Counts the tracks `librespot` failed to load in a row.
#[derive(Debug, Default)]
struct UnavailableStreak {
    count: u32,
}

impl UnavailableStreak {
    /// Records `event`, signalling a trip only once per run.
    fn record(&mut self, event: &player::PlayerEvent) -> StreakSignal {
        match event {
            player::PlayerEvent::Unavailable { .. } => {
                self.count = self.count.saturating_add(1);
                if self.count == UNAVAILABLE_STREAK_LIMIT {
                    StreakSignal::Trip
                } else {
                    StreakSignal::Unchanged
                }
            }
            player::PlayerEvent::TrackChanged { .. } | player::PlayerEvent::Playing { .. } => {
                self.count = 0;
                StreakSignal::Reset
            }
            _ => StreakSignal::Unchanged,
        }
    }
}

#[derive(Debug, Serialize)]
enum PlayerEvent {
    Changed {
        playable_id: PlayableId<'static>,
    },
    Playing {
        playable_id: PlayableId<'static>,
        position_ms: u32,
    },
    Paused {
        playable_id: PlayableId<'static>,
        position_ms: u32,
    },
    EndOfTrack {
        playable_id: PlayableId<'static>,
    },
}

impl PlayerEvent {
    /// gets the event's arguments
    pub fn args(&self) -> Vec<String> {
        match self {
            PlayerEvent::Changed { playable_id } => {
                vec!["Changed".to_string(), playable_id.uri()]
            }
            PlayerEvent::Playing {
                playable_id,
                position_ms,
            } => vec![
                "Playing".to_string(),
                playable_id.uri(),
                position_ms.to_string(),
            ],
            PlayerEvent::Paused {
                playable_id,
                position_ms,
            } => vec![
                "Paused".to_string(),
                playable_id.uri(),
                position_ms.to_string(),
            ],
            PlayerEvent::EndOfTrack { playable_id } => {
                vec!["EndOfTrack".to_string(), playable_id.uri()]
            }
        }
    }
}

fn spotify_id_to_playable_id(uri: &spotify_uri::SpotifyUri) -> anyhow::Result<PlayableId<'static>> {
    match uri {
        SpotifyUri::Track { .. } => {
            let uri = uri.to_uri();
            Ok(TrackId::from_uri(&uri)?.into_static().into())
        }
        SpotifyUri::Episode { .. } => {
            let uri = uri.to_uri();
            Ok(EpisodeId::from_uri(&uri)?.into_static().into())
        }
        _ => anyhow::bail!("unexpected spotify_id {uri:?}"),
    }
}

impl PlayerEvent {
    pub fn from_librespot_player_event(e: player::PlayerEvent) -> anyhow::Result<Option<Self>> {
        Ok(match e {
            player::PlayerEvent::TrackChanged { audio_item } => Some(PlayerEvent::Changed {
                playable_id: spotify_id_to_playable_id(&audio_item.track_id)?,
            }),
            player::PlayerEvent::Playing {
                track_id,
                position_ms,
                ..
            } => Some(PlayerEvent::Playing {
                playable_id: spotify_id_to_playable_id(&track_id)?,
                position_ms,
            }),
            player::PlayerEvent::Paused {
                track_id,
                position_ms,
                ..
            } => Some(PlayerEvent::Paused {
                playable_id: spotify_id_to_playable_id(&track_id)?,
                position_ms,
            }),
            player::PlayerEvent::EndOfTrack { track_id, .. } => Some(PlayerEvent::EndOfTrack {
                playable_id: spotify_id_to_playable_id(&track_id)?,
            }),
            _ => None,
        })
    }
}

fn execute_player_event_hook_command(
    cmd: &config::Command,
    event: &PlayerEvent,
) -> anyhow::Result<()> {
    cmd.execute(Some(event.args()))?;

    Ok(())
}

/// Create a new streaming connection
pub async fn new_connection(
    client: AppClient,
    state: SharedState,
    session: Session,
    creds: Credentials,
) -> anyhow::Result<Spirc> {
    let configs = config::get_config();
    let device = &configs.app_config.device;

    // `librespot` volume is a u16 number ranging from 0 to 65535,
    // while a percentage volume value (from 0 to 100) is used for the device configuration.
    // So we need to convert from one format to another
    let volume = (f64::from(std::cmp::min(device.volume, 100_u8)) / 100.0 * 65535.0).round() as u16;

    let connect_config = ConnectConfig {
        name: device.name.clone(),
        device_type: device.device_type.parse::<DeviceType>().unwrap_or_default(),
        initial_volume: volume,

        // non-configurable fields, use default values.
        // We may allow users to configure these fields in a future release
        is_group: false,
        disable_volume: false,
        volume_steps: 64,
        emit_set_queue_events: false,
    };

    tracing::info!("Application's connect configurations: {:?}", connect_config);

    let mixer = Arc::new(
        mixer::softmixer::SoftMixer::open(MixerConfig::default()).context("opening softmixer")?,
    );
    mixer.set_volume(volume);

    let backend = audio_backend::find(None).expect("should be able to find an audio backend");
    let player_config = PlayerConfig {
        bitrate: device
            .bitrate
            .to_string()
            .parse::<Bitrate>()
            .unwrap_or_default(),
        normalisation: device.normalization,
        ..Default::default()
    };

    tracing::info!(
        "Initializing a new integrated player with device_id={}",
        session.device_id()
    );

    let player = {
        // Clone the Option<Arc<...>> so the factory closure can move it.
        // vis_bands is Some iff enable_audio_visualization is true.
        let vis_bands = state.vis_bands.as_ref().map(Arc::clone);
        player::Player::new(
            player_config,
            session.clone(),
            mixer.get_soft_volume(),
            move || -> Box<dyn Sink> {
                let real = backend(None, AudioFormat::default());
                if let Some(ref bands) = vis_bands {
                    Box::new(crate::ui::streaming::VisualizationSink::new(
                        real,
                        Arc::clone(bands),
                        // librespot defaults to 44100 Hz; adjust here if
                        // PlayerConfig::sample_rate is changed in the future.
                        44_100.0,
                    ))
                } else {
                    real
                }
            },
        )
    };

    // When `pause_on_startup` is enabled, suppress Spotify's auto-resume of the
    // previous session by pausing the first auto-started playback. Scoped to the
    // first connection of the process so mid-session reconnects are unaffected.
    let pause_on_startup =
        configs.app_config.pause_on_startup && IS_FIRST_CONNECTION.swap(false, Ordering::SeqCst);

    let player_event_task = tokio::task::spawn({
        let mut channel = player.get_player_event_channel();
        async move {
            let mut pause_armed = pause_on_startup;
            let mut unavailable_streak = UnavailableStreak::default();
            while let Some(event) = channel.recv().await {
                match unavailable_streak.record(&event) {
                    StreakSignal::Trip => {
                        tracing::error!(
                            tracks = UNAVAILABLE_STREAK_LIMIT,
                            "Stopping the integrated player: Spotify could not load {UNAVAILABLE_STREAK_LIMIT} tracks in a row"
                        );
                        {
                            let mut player = state.player.write();
                            player.integrated_player_halt = Some(
                                IntegratedPlayerHalt::UnavailableTracks(UNAVAILABLE_STREAK_LIMIT),
                            );
                            player.settle_context_position(std::time::Instant::now());
                        }
                        client.stop_integrated_player();
                        continue;
                    }
                    StreakSignal::Reset => {
                        state.player.write().integrated_player_halt = None;
                    }
                    StreakSignal::Unchanged => {}
                }

                // Suppress Spotify's auto-resume of the previous session on
                // startup. The `librespot` connect transfer finalizes the
                // play state asynchronously, so a single reactive pause is not
                // reliable on its own:
                if pause_armed {
                    match &event {
                        // Best-effort: pause as the track starts loading, before
                        // the audio sink starts, so no audible blip occurs. This
                        // is a no-op if the transfer has not set the play state
                        // yet, so we do NOT disarm here.
                        player::PlayerEvent::Loading { .. } => {
                            client.pause_streaming_on_startup();
                        }
                        // Authoritative: playback actually started (the transfer
                        // finalized into "playing"). Pause and stop interfering.
                        player::PlayerEvent::Playing { .. } => {
                            if client.pause_streaming_on_startup() {
                                pause_armed = false;
                            }
                        }
                        // The track finished loading already paused, i.e. the
                        // `Loading` pause above took effect and no audio played.
                        player::PlayerEvent::Paused { .. } => {
                            pause_armed = false;
                        }
                        _ => {}
                    }
                }

                match PlayerEvent::from_librespot_player_event(event) {
                    Err(err) => {
                        tracing::warn!("Failed to convert a `librespot` player event into `spotify_player` player event: {err:#}");
                    }
                    Ok(Some(event)) => {
                        tracing::info!("Got a new player event: {event:?}");
                        match event {
                            PlayerEvent::Playing { .. } => {
                                let mut player = state.player.write();
                                if let Some(playback) = player.buffered_playback.as_mut() {
                                    playback.is_playing = true;
                                }
                                if let Some(ref bands) = state.vis_bands {
                                    bands.lock().is_active = true;
                                }
                            }
                            PlayerEvent::Paused { .. } => {
                                let mut player = state.player.write();
                                if let Some(playback) = player.buffered_playback.as_mut() {
                                    playback.is_playing = false;
                                }
                                if let Some(ref bands) = state.vis_bands {
                                    bands.lock().is_active = false;
                                }
                            }
                            _ => {}
                        }
                        client.update_playback_non_blocking(&state);

                        // execute a player event hook command
                        if let Some(ref cmd) = configs.app_config.player_event_hook_command {
                            if let Err(err) = execute_player_event_hook_command(cmd, &event) {
                                tracing::warn!(
                                    "Failed to execute player event hook command: {err:#}"
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                }
            }
        }
    });

    tracing::info!("Starting an integrated Spotify player using librespot's spirc protocol");

    let (spirc, spirc_task) = Spirc::new(connect_config, session, creds, player, mixer)
        .await
        .context("initialize spirc")?;

    tokio::task::spawn(async move {
        tokio::select! {
            () = spirc_task => {},
            _ = player_event_task => {}
        }
    });

    tracing::info!("New streaming connection has been established!");

    Ok(spirc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> SpotifyUri {
        SpotifyUri::from_uri("spotify:track:4uLU6hMCjMI75M1A2tKUQC").expect("valid track URI")
    }

    fn unavailable() -> player::PlayerEvent {
        player::PlayerEvent::Unavailable {
            play_request_id: 1,
            track_id: track(),
        }
    }

    fn playing() -> player::PlayerEvent {
        player::PlayerEvent::Playing {
            play_request_id: 1,
            track_id: track(),
            position_ms: 0,
        }
    }

    fn record_all(
        streak: &mut UnavailableStreak,
        events: &[player::PlayerEvent],
    ) -> Vec<StreakSignal> {
        events.iter().map(|event| streak.record(event)).collect()
    }

    #[test]
    fn trips_once_when_the_run_reaches_the_limit() {
        let mut streak = UnavailableStreak::default();

        let signals = record_all(
            &mut streak,
            &(0..8).map(|_| unavailable()).collect::<Vec<_>>(),
        );

        let trips = signals.iter().filter(|s| **s == StreakSignal::Trip).count();
        assert_eq!(trips, 1);
        assert_eq!(
            signals[UNAVAILABLE_STREAK_LIMIT as usize - 1],
            StreakSignal::Trip
        );
    }

    #[test]
    fn a_playing_track_ends_the_run() {
        let mut streak = UnavailableStreak::default();
        let mut events: Vec<_> = (1..UNAVAILABLE_STREAK_LIMIT)
            .map(|_| unavailable())
            .collect();
        events.push(playing());
        events.extend((1..UNAVAILABLE_STREAK_LIMIT).map(|_| unavailable()));

        let signals = record_all(&mut streak, &events);

        assert!(!signals.contains(&StreakSignal::Trip));
        assert_eq!(
            signals[UNAVAILABLE_STREAK_LIMIT as usize - 1],
            StreakSignal::Reset
        );
    }

    #[test]
    fn other_events_leave_the_run_alone() {
        let mut streak = UnavailableStreak::default();
        let mut events: Vec<_> = (1..UNAVAILABLE_STREAK_LIMIT)
            .map(|_| unavailable())
            .collect();
        events.push(player::PlayerEvent::Stopped {
            play_request_id: 1,
            track_id: track(),
        });
        events.push(unavailable());

        let signals = record_all(&mut streak, &events);

        assert_eq!(signals.last(), Some(&StreakSignal::Trip));
    }
}
