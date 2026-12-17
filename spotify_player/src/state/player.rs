use super::model::{
    AlbumId, ArtistId, ContextId, Device, PlayableId, PlaybackMetadata, PlaylistId, ShowId,
    TracksId,
};
use super::queue::CustomQueue;

/// The playback last reported with a Spotify-tracked context.
///
/// Spotify forgets a session's context after it sits idle, and `librespot` then rebuilds the
/// queue from the bare current track. This is the app's own record of what was playing, kept
/// so a new session can restore the context and position that Spotify no longer has.
#[derive(Clone, Debug)]
pub struct ContextPlayback {
    pub context_id: ContextId,
    pub playable_id: PlayableId<'static>,
    pub position: chrono::Duration,
    pub duration: chrono::Duration,
    pub is_playing: bool,
    /// When `position` was current, while the track is still playing on from it.
    pub playing_since: Option<std::time::Instant>,
    pub repeat_state: rspotify::model::RepeatState,
    pub shuffle_state: bool,
}

/// Player state
#[derive(Default, Debug)]
pub struct PlayerState {
    pub devices: Vec<Device>,

    pub playback: Option<rspotify::model::CurrentPlaybackContext>,
    pub playback_last_updated_time: Option<std::time::Instant>,
    /// A buffered state to speedup the feedback of playback metadata update to user
    // Related issue: https://github.com/aome510/spotify-player/issues/109
    pub buffered_playback: Option<PlaybackMetadata>,
    pub context_playback: Option<ContextPlayback>,

    pub queue: Option<rspotify::model::CurrentUserQueue>,

    /// The currently playing Tracks context (for contexts not tracked by Spotify's playback, e.g. liked/top tracks)
    pub currently_playing_tracks_id: Option<TracksId>,

    /// App-managed custom queue for full playlist/album playback.
    /// Active when the integrated librespot player is streaming and the user
    /// started playback from a track-table context.
    pub custom_queue: Option<CustomQueue>,

    /// Why the app stopped the integrated player, shown until a track loads again.
    pub integrated_player_halt: Option<IntegratedPlayerHalt>,
}

/// A reason the app stopped the integrated player itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntegratedPlayerHalt {
    /// `librespot` failed to load this many tracks in a row.
    UnavailableTracks(u32),
}

impl IntegratedPlayerHalt {
    /// The line shown in the playback window, naming `restart_key` when the restart command is bound.
    pub fn message(self, restart_key: Option<&str>) -> String {
        let restart = match restart_key {
            Some(key) => format!("Press {key} to reconnect."),
            None => "Run `RestartIntegratedClient` to reconnect.".to_string(),
        };
        match self {
            Self::UnavailableTracks(count) => {
                format!("Player stopped: Spotify couldn't load {count} tracks in a row. {restart}")
            }
        }
    }
}

impl PlayerState {
    /// Get the current playback
    ///
    /// # Note
    /// Because playback metadata stored inside the player state is buffered,
    /// the returned playback is estimated based on the available data.
    pub fn current_playback(&self) -> Option<rspotify::model::CurrentPlaybackContext> {
        let mut playback = self.playback.clone()?;

        // update the playback's progress based on the `playback_last_updated_time`
        playback.progress = playback.progress.map(|d| {
            d + if playback.is_playing {
                chrono::Duration::from_std(self.playback_last_updated_time.unwrap().elapsed())
                    .unwrap()
            } else {
                chrono::Duration::zero()
            }
        });

        // update the playback's metadata based on the `buffered_playback` metadata
        if let Some(ref p) = self.buffered_playback {
            playback.device.name.clone_from(&p.device_name);
            playback.device.id.clone_from(&p.device_id);
            playback.is_playing = p.is_playing;
            playback.device.volume_percent = p.volume;
            playback.repeat_state = p.repeat_state;
            playback.shuffle_state = p.shuffle_state;
        }

        Some(playback)
    }

    pub fn currently_playing(&self) -> Option<&rspotify::model::PlayableItem> {
        self.playback.as_ref().and_then(|p| p.item.as_ref())
    }

    pub fn playback_progress(&self) -> Option<chrono::Duration> {
        match self.playback {
            None => None,
            Some(ref playback) => {
                let progress = playback.progress.unwrap()
                    + if playback.is_playing {
                        chrono::Duration::from_std(
                            self.playback_last_updated_time.unwrap().elapsed(),
                        )
                        .ok()?
                    } else {
                        chrono::Duration::zero()
                    };
                Some(progress)
            }
        }
    }

    pub fn playing_context_id(&self) -> Option<ContextId> {
        match self.playback {
            Some(ref playback) => match playback.context {
                Some(_) => self.spotify_context_id(),
                None => self
                    .custom_queue
                    .as_ref()
                    .and_then(|q| q.source_context().cloned())
                    .or_else(|| {
                        self.currently_playing_tracks_id
                            .clone()
                            .map(ContextId::Tracks)
                    }),
            },
            None => None,
        }
    }

    /// The context Spotify itself reports for the current playback.
    fn spotify_context_id(&self) -> Option<ContextId> {
        let context = self.playback.as_ref()?.context.as_ref()?;
        let uri = crate::utils::parse_uri(&context.uri);
        match context._type {
            rspotify::model::Type::Playlist => Some(ContextId::Playlist(
                PlaylistId::from_uri(&uri).ok()?.into_static(),
            )),
            rspotify::model::Type::Album => Some(ContextId::Album(
                AlbumId::from_uri(&uri).ok()?.into_static(),
            )),
            rspotify::model::Type::Artist => Some(ContextId::Artist(
                ArtistId::from_uri(&uri).ok()?.into_static(),
            )),
            rspotify::model::Type::Show => {
                Some(ContextId::Show(ShowId::from_uri(&uri).ok()?.into_static()))
            }
            _ => None,
        }
    }

    /// Move the recorded position on by the time played since it was fetched, up to the end
    /// of the track.
    ///
    /// Playback is fetched when it changes rather than continuously, so mid-track the recorded
    /// position is where the track last started or resumed. Call this as the integrated
    /// player goes away: the time after that is silence and must not count as played.
    pub fn settle_context_position(&mut self, now: std::time::Instant) {
        let Some(recorded) = self.context_playback.as_mut() else {
            return;
        };
        let Some(since) = recorded.playing_since.take() else {
            return;
        };
        let played = chrono::Duration::from_std(now.duration_since(since))
            .expect("time since the last fetch fits a chrono duration");
        recorded.position = (recorded.position + played).min(recorded.duration);
    }

    /// Record the current playback as the context to restore from.
    ///
    /// A playback without a context keeps the record while it is for the same item: that is
    /// what a queue rebuilt by `librespot` from a forgotten context looks like. A different
    /// item without a context is a deliberate change of playback and clears it.
    pub fn record_context_playback(&mut self) {
        let Some(playback) = self.playback.as_ref() else {
            return;
        };
        let Some((playable_id, duration)) = playback.item.as_ref().and_then(playable) else {
            return;
        };

        match self.spotify_context_id() {
            Some(context_id) => {
                self.context_playback = Some(ContextPlayback {
                    context_id,
                    playable_id,
                    position: playback.progress.unwrap_or_default(),
                    duration,
                    is_playing: playback.is_playing,
                    playing_since: self
                        .playback_last_updated_time
                        .filter(|_| playback.is_playing),
                    repeat_state: playback.repeat_state,
                    shuffle_state: playback.shuffle_state,
                });
            }
            None => {
                if self
                    .context_playback
                    .as_ref()
                    .is_some_and(|p| p.playable_id != playable_id)
                {
                    self.context_playback = None;
                }
            }
        }
    }
}

/// The ID and duration of an item, or `None` for one without an ID.
fn playable(
    item: &rspotify::model::PlayableItem,
) -> Option<(PlayableId<'static>, chrono::Duration)> {
    match item {
        rspotify::model::PlayableItem::Track(track) => {
            Some((PlayableId::Track(track.id.clone()?), track.duration))
        }
        rspotify::model::PlayableItem::Episode(episode) => {
            Some((PlayableId::Episode(episode.id.clone()), episode.duration))
        }
        rspotify::model::PlayableItem::Unknown(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rspotify::prelude::Id;

    const ALBUM: &str = "spotify:album:0W7hnvv5WZKfBAHiv4rAK6";
    const TRACK_A: &str = "2B4JRUBFEDefAxHl89zl8m";
    const TRACK_B: &str = "488DyPi7XyhYa3GvYxL3ds";

    fn playback(
        track_id: &str,
        context_uri: Option<&str>,
        progress_ms: u64,
        is_playing: bool,
    ) -> rspotify::model::CurrentPlaybackContext {
        let context = context_uri.map(
            |uri| serde_json::json!({"uri": uri, "href": "", "external_urls": {}, "type": "album"}),
        );
        serde_json::from_value(serde_json::json!({
            "device": {
                "id": "device", "is_active": true, "is_private_session": false,
                "is_restricted": false, "name": "device", "type": "Computer",
                "volume_percent": 50
            },
            "repeat_state": "context",
            "shuffle_state": true,
            "context": context,
            "timestamp": 0,
            "progress_ms": progress_ms,
            "is_playing": is_playing,
            "item": {
                "album": {}, "artists": [], "disc_number": 1, "duration_ms": 300_000,
                "explicit": false, "external_urls": {}, "href": null, "id": track_id,
                "is_local": false, "name": "track", "preview_url": null,
                "track_number": 1, "type": "track"
            },
            "currently_playing_type": "track",
            "actions": {"disallows": {}}
        }))
        .expect("fixture matches rspotify's playback model")
    }

    fn state_after(playbacks: &[rspotify::model::CurrentPlaybackContext]) -> PlayerState {
        let mut state = PlayerState::default();
        for playback in playbacks {
            state.playback = Some(playback.clone());
            state.record_context_playback();
        }
        state
    }

    #[test]
    fn records_playback_with_context() {
        let state = state_after(&[playback(TRACK_A, Some(ALBUM), 231_000, false)]);

        let recorded = state.context_playback.expect("recorded");
        assert_eq!(recorded.context_id.uri(), ALBUM);
        assert_eq!(recorded.playable_id.id(), TRACK_A);
        assert_eq!(recorded.position.num_milliseconds(), 231_000);
        assert!(!recorded.is_playing);
        assert_eq!(recorded.repeat_state, rspotify::model::RepeatState::Context);
        assert!(recorded.shuffle_state);
    }

    #[test]
    fn keeps_record_when_same_item_loses_its_context() {
        let state = state_after(&[
            playback(TRACK_A, Some(ALBUM), 231_000, false),
            playback(TRACK_A, None, 0, true),
        ]);

        let recorded = state.context_playback.expect("recorded");
        assert_eq!(recorded.context_id.uri(), ALBUM);
        assert_eq!(recorded.position.num_milliseconds(), 231_000);
        assert!(!recorded.is_playing);
    }

    #[test]
    fn clears_record_when_a_different_item_plays_without_context() {
        let state = state_after(&[
            playback(TRACK_A, Some(ALBUM), 231_000, false),
            playback(TRACK_B, None, 0, true),
        ]);

        assert!(state.context_playback.is_none());
    }

    #[test]
    fn ignores_absent_playback() {
        let mut state = state_after(&[playback(TRACK_A, Some(ALBUM), 231_000, false)]);
        state.playback = None;
        state.record_context_playback();

        assert!(state.context_playback.is_some());
    }

    /// A state whose last playback was fetched `elapsed_secs` before the returned instant.
    fn state_fetched_before(
        playback: rspotify::model::CurrentPlaybackContext,
        elapsed_secs: u64,
    ) -> (PlayerState, std::time::Instant) {
        let fetched_at = std::time::Instant::now();
        let mut state = PlayerState {
            playback: Some(playback),
            playback_last_updated_time: Some(fetched_at),
            ..Default::default()
        };
        state.record_context_playback();
        let now = fetched_at + std::time::Duration::from_secs(elapsed_secs);
        (state, now)
    }

    fn recorded_position_ms(state: &PlayerState) -> i64 {
        let recorded = state.context_playback.as_ref().expect("recorded");
        recorded.position.num_milliseconds()
    }

    #[test]
    fn settling_counts_the_time_played_since_the_last_fetch() {
        let (mut state, now) =
            state_fetched_before(playback(TRACK_A, Some(ALBUM), 3_000, true), 148);

        state.settle_context_position(now);

        assert_eq!(recorded_position_ms(&state), 151_000);
        assert!(state.context_playback.expect("recorded").is_playing);
    }

    #[test]
    fn settling_leaves_a_paused_position_alone() {
        let (mut state, now) =
            state_fetched_before(playback(TRACK_A, Some(ALBUM), 231_000, false), 3_600);

        state.settle_context_position(now);

        assert_eq!(recorded_position_ms(&state), 231_000);
    }

    #[test]
    fn settling_twice_counts_the_time_played_once() {
        let (mut state, now) =
            state_fetched_before(playback(TRACK_A, Some(ALBUM), 3_000, true), 30);

        state.settle_context_position(now);
        state.settle_context_position(now + std::time::Duration::from_secs(60));

        assert_eq!(recorded_position_ms(&state), 33_000);
    }

    #[test]
    fn settling_stops_at_the_end_of_the_track() {
        let (mut state, now) =
            state_fetched_before(playback(TRACK_A, Some(ALBUM), 295_000, true), 10);

        state.settle_context_position(now);

        assert_eq!(recorded_position_ms(&state), 300_000);
    }

    #[test]
    fn halt_message_names_the_bound_restart_key() {
        assert_eq!(
            IntegratedPlayerHalt::UnavailableTracks(5).message(Some("R")),
            "Player stopped: Spotify couldn't load 5 tracks in a row. Press R to reconnect."
        );
    }

    #[test]
    fn halt_message_names_the_command_when_no_key_is_bound() {
        assert_eq!(
            IntegratedPlayerHalt::UnavailableTracks(5).message(None),
            "Player stopped: Spotify couldn't load 5 tracks in a row. Run `RestartIntegratedClient` to reconnect."
        );
    }
}
