use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use crate::command_palette;
use crate::domain::{
    MAX_VOLUME, Section, SectionFilter, Stream as AudioStream, StreamKind, cubic_to_linear,
    linear_to_cubic,
};
use crate::geometry::Geometry;
use crate::pipewire_worker::{Command, Event as WorkerEvent};
use crate::profile::{AppSettings, DeviceSettings, Pending, Profile, ProfileStore};
use crate::store;

/// How long an edit waits before it is written out. Long enough to collapse a
/// slider drag into one write, short enough that a crash loses little.
const AUTOSAVE_DELAY: Duration = Duration::from_millis(500);

/// How long a failed save waits for the next attempt.
const SAVE_RETRY_DELAY: Duration = Duration::from_secs(10);

/// Row-collapse key for an application stream. Streams sharing an
/// `app_identity()` collapse into one row; those without identifying
/// props fall back to a synthetic `node:<id>` key.
pub fn app_row_key(s: &AudioStream) -> String {
    s.app_identity().unwrap_or_else(|| format!("node:{}", s.id))
}

/// Node ids of every application stream in the row keyed by `key`.
pub fn members_of_app_row(state: &App, key: &str) -> Vec<u32> {
    state
        .streams
        .iter()
        .filter(|(_, s)| matches!(s.kind, StreamKind::Application))
        .filter(|(_, s)| app_row_key(s) == key)
        .map(|(id, _)| *id)
        .collect()
}

// Keep an application row visible after its backing Node disappears, so
// apps that destroy+recreate their stream (Chrome, media players) stay in
// the list and the user can pre-arm settings. The row persists until a
// fresh stream from the same app reclaims it via the StreamAdded eviction.

pub struct App {
    pub streams: BTreeMap<u32, AudioStream>,
    // Node ids whose backing Node is gone but whose row is still shown.
    // Cleared when a fresh stream from the same app reclaims the slot.
    pub tombstoned: HashSet<u32>,
    /// The idle rows whose stream did not close but went out of sight with the
    /// connection, each with what was last seen of that stream.
    pub lost: BTreeMap<u32, AudioStream>,
    /// App-group row keys the user has expanded into per-member sub-rows.
    /// Empty by default. Stale entries are harmless: the UI only consults
    /// them for groups that still exist.
    pub expanded_groups: HashSet<String>,
    /// First-seen sequence number per app-stream node id. The UI sorts
    /// the app strip by this so rows keep their slot even when PipeWire
    /// assigns a fresh (higher) node id on reconnect. Tombstone-eviction
    /// copies the old id's seq to the new id.
    pub app_order: BTreeMap<u32, u64>,
    /// Monotonic counter for fresh app rows. Bumped only when a new row
    /// doesn't inherit a seq from an evicted tombstone; wrapping is fine.
    pub app_seq: u64,
    /// PipeWire cannot be reached, so there is nothing to mix until the worker
    /// has it back.
    pub offline: bool,
    pub profiles: ProfileStore,
    /// Active-profile entries with no matching live stream at apply time.
    /// Consumed as matching streams arrive; cleared on profile switch or
    /// delete.
    pub pending: Pending,
    /// `Some(_)` while a profile management modal is visible. `ModalDismiss`
    /// clears it; `ModalConfirm` turns it into the real action.
    pub modal: Option<Modal>,
    /// Set by user-action messages that mutate live state. `AutoSaveTick`
    /// snapshots the active profile when it sees this, then clears it.
    /// Worker echoes don't dirty, so changes from other tools (pavucontrol)
    /// don't bleed into the profile.
    pub dirty: bool,
    /// Last-known window geometry, the header section of the state file.
    pub geometry: Geometry,
    /// The file is behind the profiles and geometry held here: the window
    /// moved, or the last save failed. Parallel to `dirty`, which also has
    /// live device state to fold into the profile first.
    pub file_stale: bool,
    /// Why the last save failed, until one succeeds.
    pub save_error: Option<String>,
    /// What became of a state file that would not load, until dismissed.
    pub load_error: Option<String>,
    /// Where to persist the unified state file. `None` disables on-disk
    /// persistence (tests, or environments missing XDG_CONFIG_HOME and HOME).
    pub store_path: Option<PathBuf>,
    /// The Ctrl+K command palette while it is open, `None` while it is not.
    /// Closing drops the state, so a query cannot outlive the panel that
    /// showed it.
    pub palette: Option<CommandPalette>,
    /// Live IN/OUT/APP column visibility. Seeded from the active profile,
    /// flipped by `ToggleSection`, folded back on save so each profile
    /// reopens with its own layout. Read via [`App::shows_section`].
    pub section_filter: SectionFilter,
}

impl App {
    /// How long to wait before saving, or `None` when the file has everything.
    pub fn save_due_in(&self) -> Option<Duration> {
        if !self.dirty && !self.file_stale {
            return None;
        }
        Some(match self.save_error {
            Some(_) => SAVE_RETRY_DELAY,
            None => AUTOSAVE_DELAY,
        })
    }

    /// Whether `section`'s column group is currently shown, per the live
    /// section filter (which mirrors the active profile).
    pub fn shows_section(&self, section: Section) -> bool {
        self.section_filter.shows(section)
    }

    /// Whether the global-mute toggle reads as "on": at least one output
    /// sink exists and every one of them is muted. Derived from live state.
    pub fn all_outputs_muted(&self) -> bool {
        let mut any = false;
        for s in self.streams.values() {
            if matches!(s.kind, StreamKind::Sink) {
                any = true;
                if !s.muted {
                    return false;
                }
            }
        }
        any
    }
}

/// The command palette's live state, held only while the overlay is open.
///
/// A default value is a freshly opened palette, which is what makes closing
/// and reopening a reset rather than something the reducer has to remember to
/// do field by field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandPalette {
    /// Live contents of the search box.
    pub query: String,
    /// Highlighted-row index into the *filtered* command list, for Up/Down
    /// navigation and the row Enter executes.
    pub selected: usize,
    /// First row of the filtered list the panel shows. Navigation keeps the
    /// selection inside the window it opens; the wheel moves it on its own.
    pub scroll: usize,
}

impl CommandPalette {
    /// Move the list so the selected row is on screen. The window is the
    /// nominal one; a window too short for that many rows is layout's to
    /// narrow further.
    fn follow_selection(&mut self) {
        self.scroll = command_palette::scroll_into_view(
            self.scroll,
            self.selected,
            command_palette::VISIBLE_ROWS,
        );
    }
}

/// Profile-management modal state.
#[derive(Debug, Clone, PartialEq)]
pub enum Modal {
    /// Create a new profile from the current live state.
    CreateProfile { name: String, error: Option<String> },
    /// Rename `old_name` to `name`. Pre-filled with the existing name.
    RenameProfile {
        old_name: String,
        name: String,
        error: Option<String>,
    },
    /// Confirm deletion of `name`. No input field, just a Y/N gate.
    DeleteProfile { name: String },
}

#[derive(Debug, Clone)]
pub enum Message {
    // Boxed: the Stream payload dwarfs the other variants.
    Worker(Box<WorkerEvent>),
    /// The user has read the notice above the mixer.
    NoticeDismissed,
    VolumeChanged(u32, f32),
    MuteToggled(u32),
    /// Collapsed app-row slider drag. Proportional master: rescales every
    /// member by `cubic / V_old` (V_old = max of member cubics) so relative
    /// levels hold. When V_old is ~0 (all silent) just write `cubic` to all.
    GroupVolumeChanged {
        key: String,
        cubic: f32,
    },
    /// Collapsed app-row mute. If every member is muted, unmute all;
    /// otherwise mute all.
    GroupMuteToggled(String),
    /// Pin every member of a collapsed app row to `sink_id`.
    GroupSetStreamTarget {
        key: String,
        sink_id: u32,
    },
    /// Clear the per-stream pin on every member of a collapsed app row.
    GroupClearStreamTarget(String),
    /// Toggle an app row between collapsed aggregate and per-member
    /// sub-columns. No-op for single-member groups.
    GroupToggleExpanded(String),
    // Note: [`Message::changes_columns`] names the variants that alter how many
    // columns the strip holds. A new one belongs in that list.
    /// The MPRIS player cache changed; the UI re-reads it on the next
    /// refresh. Carries no data (the cache lives in the UI's Mpris handle).
    MprisChanged,
    MakeDefault(u32),
    /// Mark this input device the default audio source. Capture-side
    /// mirror of [`Self::MakeDefault`]; re-clicking the default is a no-op.
    MakeDefaultSource(u32),
    /// Toggle one column group's visibility and dirty the active profile.
    ToggleSection(Section),
    /// Mute or unmute every output sink in one gesture. If any output is
    /// unmuted it mutes all, otherwise unmutes all.
    MuteAllToggled,
    /// Pin an app stream's output to a specific sink. Re-clicking the
    /// active sink is a no-op; unpinning is `ClearStreamTarget`.
    SetStreamTarget {
        app_id: u32,
        sink_id: u32,
    },
    /// Clear the per-stream `target.object` override so the app follows
    /// the default sink again.
    ClearStreamTarget(u32),
    /// Clear every per-app pin in one click (the "Reset all" button).
    ResetAllStreamTargets,
    /// Apply the named profile: push each entry to matching live streams,
    /// set the default sink, and stash unmatched entries in `pending`.
    ApplyProfile(String),
    /// Remove a profile by name. If active, clears `pending` and the
    /// active marker.
    DeleteProfile(String),
    /// Drag-and-drop reorder: move `name` immediately before/after
    /// `target`. No-op reorders skip persistence.
    ReorderProfile {
        name: String,
        target: String,
        before: bool,
    },
    /// Open the "create profile" modal with an empty name buffer.
    OpenCreateProfileModal,
    /// Open the rename modal, pre-filled with the profile's current name.
    OpenRenameProfileModal(String),
    /// Open the delete-confirm modal for an existing profile.
    OpenDeleteProfileModal(String),
    /// Live edits in the modal's name field (create / rename).
    ModalNameChanged(String),
    /// Confirm the open modal. Empty/whitespace names keep it open with
    /// an inline error.
    ModalConfirm,
    /// Close the modal without applying its action.
    ModalDismiss,
    /// Debounce tick. Snapshots a dirty active profile and/or persists
    /// dirty geometry; otherwise a no-op.
    AutoSaveTick,
    /// Window resize / maximize notification. width/height carry the last
    /// normal-state size (not the maximized or tiled size), so this is the size
    /// to restore next launch. `fitted` says that width came from the fit, in
    /// which case the next launch works it out again rather than restoring it.
    GeometryChanged {
        width: u32,
        height: u32,
        maximized: bool,
        fitted: bool,
    },
    /// Toggle the Ctrl+K command palette, clearing query and selection.
    TogglePalette,
    /// Live edits in the palette's search field; resets selection to 0.
    PaletteQueryChanged(String),
    /// Move the highlighted palette row up, wrapping to the last row.
    PaletteSelectPrev,
    /// Move the highlighted palette row down, wrapping to 0.
    PaletteSelectNext,
    /// Show the palette list from this row down. Moves the window under the
    /// selection without changing which row is selected; the sender clamps it
    /// to the list, since only the projection knows how many rows fit.
    PaletteScrollTo(usize),
}

impl Message {
    /// Whether this is the user asking for a different set of columns, as
    /// opposed to the stream list changing under them.
    ///
    /// A window standing at its columns' width follows these, the way a window
    /// grows when a disclosure is twisted open: the user asked for the content,
    /// so the window making room for it is the consequence of their own press.
    /// A stream starting on its own gets no such licence.
    pub fn changes_columns(&self) -> bool {
        matches!(
            self,
            Message::GroupToggleExpanded(_) | Message::ToggleSection(_)
        )
    }
}

pub fn boot() -> App {
    boot_from(store::state_path())
}

/// An App with nothing loaded and no persistence. Tests and headless render
/// harnesses use this so they never read (or write) the developer's real state.
pub fn empty() -> App {
    boot_from(None)
}

/// Build the app from an optional state file.
///
/// Load state but don't auto-apply device settings: WirePlumber already
/// restores per-app volumes, and re-asserting them would surprise the user.
/// Pure view state (the section filter) is restored, no audio side effects.
fn boot_from(store_path: Option<PathBuf>) -> App {
    let (loaded, load_error) = match store_path.as_deref() {
        Some(p) => match store::load_from(p) {
            Ok(s) => (s, None),
            // Booting from defaults means the first save would write over the
            // file that would not load, so it is set aside first.
            Err(e) => {
                eprintln!("load state: {e:#}");
                let note = match store::quarantine(p) {
                    Ok(kept) => {
                        let kept = kept.file_name().unwrap_or(kept.as_os_str());
                        format!(
                            "Profiles could not be read. The old file is kept as {}",
                            kept.display()
                        )
                    }
                    Err(e) => {
                        eprintln!("load state: {e:#}");
                        "Profiles could not be read, and saving will replace them".to_string()
                    }
                };
                (store::State::default(), Some(note))
            }
        },
        None => (store::State::default(), None),
    };
    let store::State {
        window: geometry,
        profiles,
    } = loaded;

    let mut app = App {
        streams: BTreeMap::new(),
        tombstoned: HashSet::new(),
        lost: BTreeMap::new(),
        expanded_groups: HashSet::new(),
        app_order: BTreeMap::new(),
        app_seq: 0,
        offline: false,
        profiles,
        pending: Pending::default(),
        modal: None,
        dirty: false,
        geometry,
        file_stale: false,
        save_error: None,
        load_error,
        store_path,
        palette: None,
        section_filter: SectionFilter::default(),
    };
    ensure_active_profile(&mut app);
    app
}

/// Enforce the "always at least one profile, and it is active" invariant,
/// then mirror the active profile's section filter into live view state.
/// Device settings are never auto-applied here.
fn ensure_active_profile(state: &mut App) {
    if state.profiles.profiles.is_empty() {
        state.profiles.profiles.push(Profile {
            name: "Default".to_string(),
            ..Profile::default()
        });
    }
    let active_valid = state
        .profiles
        .active
        .as_deref()
        .is_some_and(|a| state.profiles.find(a).is_some());
    if !active_valid {
        state.profiles.active = state.profiles.profiles.first().map(|p| p.name.clone());
    }
    if let Some(active) = state.profiles.active.as_deref()
        && let Some(profile) = state.profiles.find(active)
    {
        state.section_filter = profile.section_filter;
    }
}

/// Reduce one message into `state`, pushing whatever the audio server has to be
/// told onto `out`. Nothing is sent from here: the caller owns the worker and
/// drains the commands, which is what keeps this a pure function of its inputs
/// and lets the tests read back what a gesture would have done.
pub fn update(state: &mut App, message: Message, out: &mut Vec<Command>) {
    match message {
        Message::Worker(evt) => match *evt {
            WorkerEvent::StreamAdded(s) | WorkerEvent::StreamUpdated(s) => {
                // An update can be the first to name the app, so it counts as
                // the stream coming back until it has.
                let handover = take_over_idle_row(state, &s);
                make_room_for(state, s.id);
                let new_id = s.id;
                let kind = s.kind;
                state.streams.insert(new_id, s);

                // First-seen seq so the strip orders by arrival, not node
                // id. Inherit from the idle row, else mint fresh on first
                // sight, else leave an existing seq alone.
                if matches!(kind, StreamKind::Application)
                    && let std::collections::btree_map::Entry::Vacant(slot) =
                        state.app_order.entry(new_id)
                {
                    let seq = handover.seq.unwrap_or_else(|| {
                        let next = state.app_seq;
                        state.app_seq = state.app_seq.wrapping_add(1);
                        next
                    });
                    slot.insert(seq);
                }

                // Pending profile entries fulfill on a matching stream.
                // What the idle row hands over comes after, so in-session
                // edits beat the saved profile.
                consume_pending_for_stream(state, new_id, out);
                apply_handover(state, new_id, handover, out);
            }
            WorkerEvent::StreamRemoved(id) => close_stream(state, id),
            WorkerEvent::Connected => state.offline = false,
            WorkerEvent::Disconnected => {
                state.offline = true;
                lose_streams(state);
            }
        },
        Message::VolumeChanged(id, slider_cubic) => {
            // Sliders are perceptual (cubic); PipeWire wants linear gain.
            let linear = cubic_to_linear(slider_cubic);
            if let Some(s) = state.streams.get_mut(&id) {
                s.set_uniform_volume(linear);
            }
            // Tombstoned rows have no live Node; skip the command. The
            // local update is replayed if the app reconnects.
            if !state.tombstoned.contains(&id) {
                out.push(Command::SetVolume {
                    node_id: id,
                    volume: linear,
                });
            }
            mark_dirty(state);
        }
        Message::MuteToggled(id) => {
            let tombstoned = state.tombstoned.contains(&id);
            let toggle = state.streams.get_mut(&id).map(|s| {
                s.muted = !s.muted;
                (s.muted, s.average_volume())
            });
            if tombstoned {
                // Local flip only; the reconnect path replays it. Still
                // dirty so the autosave tick keeps the gesture.
                mark_dirty(state);
                return;
            }
            if let Some((muted, volume)) = toggle {
                send_mute_reassert(out, id, muted, volume);
            }
            mark_dirty(state);
        }
        Message::GroupVolumeChanged { key, cubic } => {
            let cubic = cubic.clamp(0.0, MAX_VOLUME);
            let members = members_of_app_row(state, &key);
            if members.is_empty() {
                return;
            }
            apply_group_volume(state, &members, cubic, out);
            mark_dirty(state);
        }
        Message::GroupMuteToggled(key) => {
            let members = members_of_app_row(state, &key);
            if members.is_empty() {
                return;
            }
            apply_group_mute(state, &members, out);
            mark_dirty(state);
        }
        Message::GroupSetStreamTarget { key, sink_id } => {
            let sink_name = state
                .streams
                .get(&sink_id)
                .filter(|s| matches!(s.kind, StreamKind::Sink))
                .and_then(|s| s.node_name.clone());
            let Some(sink_name) = sink_name else { return };
            let members = members_of_app_row(state, &key);
            apply_group_target(state, &members, Some(&sink_name), out);
            mark_dirty(state);
        }
        Message::GroupClearStreamTarget(key) => {
            let members = members_of_app_row(state, &key);
            apply_group_target(state, &members, None, out);
            mark_dirty(state);
        }
        Message::GroupToggleExpanded(key) => {
            // Only multi-member groups have anything to expand into.
            let member_count = members_of_app_row(state, &key).len();
            if member_count <= 1 {
                state.expanded_groups.remove(&key);
                return;
            }
            if !state.expanded_groups.insert(key.clone()) {
                state.expanded_groups.remove(&key);
            }
        }
        Message::MprisChanged => {}
        Message::MakeDefault(id) => make_default(state, id, StreamKind::Sink, out),
        Message::MakeDefaultSource(id) => make_default(state, id, StreamKind::Source, out),
        Message::ToggleSection(section) => {
            state.section_filter.toggle(section);
            mark_dirty(state);
        }
        Message::NoticeDismissed => state.load_error = None,
        Message::MuteAllToggled => {
            // If anything is unmuted, mute all outputs; else unmute all.
            let target_mute = !state.all_outputs_muted();
            let sink_ids: Vec<u32> = state
                .streams
                .values()
                .filter(|s| matches!(s.kind, StreamKind::Sink))
                .map(|s| s.id)
                .collect();
            for id in sink_ids {
                set_sink_mute(state, id, target_mute, out);
            }
            mark_dirty(state);
        }
        Message::SetStreamTarget { app_id, sink_id } => {
            let sink_name = state
                .streams
                .get(&sink_id)
                .filter(|s| matches!(s.kind, StreamKind::Sink))
                .and_then(|s| s.node_name.clone());
            let Some(sink_name) = sink_name else {
                return;
            };
            // Optimistic local update so the UI stays snappy; the
            // metadata listener echoes the write back later.
            set_app_target(state, app_id, Some(&sink_name), out);
            mark_dirty(state);
        }
        Message::ResetAllStreamTargets => {
            let ids: Vec<u32> = state
                .streams
                .iter()
                .filter(|(_, s)| {
                    matches!(s.kind, StreamKind::Application) && s.target_sink_name.is_some()
                })
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                set_app_target(state, id, None, out);
            }
            mark_dirty(state);
        }
        Message::ClearStreamTarget(app_id) => {
            set_app_target(state, app_id, None, out);
            mark_dirty(state);
        }
        Message::ApplyProfile(name) => {
            apply_profile(state, &name, out);
        }
        Message::DeleteProfile(name) => {
            let was_active = state.profiles.active.as_deref() == Some(name.as_str());
            if state.profiles.remove(&name) {
                if was_active {
                    state.pending = Pending::default();
                }
                ensure_active_profile(state);
                persist_state(state);
            }
        }
        Message::ReorderProfile {
            name,
            target,
            before,
        } => {
            if state.profiles.reorder(&name, &target, before) {
                persist_state(state);
            }
        }
        Message::OpenCreateProfileModal => {
            state.modal = Some(Modal::CreateProfile {
                name: String::new(),
                error: None,
            });
        }
        Message::OpenRenameProfileModal(old_name) => {
            if state.profiles.find(&old_name).is_some() {
                state.modal = Some(Modal::RenameProfile {
                    name: old_name.clone(),
                    old_name,
                    error: None,
                });
            }
        }
        Message::OpenDeleteProfileModal(name) => {
            if state.profiles.find(&name).is_some() {
                state.modal = Some(Modal::DeleteProfile { name });
            }
        }
        Message::ModalNameChanged(value) => match state.modal.as_mut() {
            Some(Modal::CreateProfile { name, error }) => {
                *name = value;
                *error = None;
            }
            Some(Modal::RenameProfile { name, error, .. }) => {
                *name = value;
                *error = None;
            }
            _ => {}
        },
        Message::ModalConfirm => {
            confirm_modal(state);
        }
        Message::ModalDismiss => {
            state.modal = None;
        }
        Message::AutoSaveTick => {
            autosave(state);
        }
        Message::GeometryChanged {
            width,
            height,
            maximized,
            fitted,
        } => {
            let next = Geometry {
                width,
                height,
                maximized,
                fitted,
            };
            if state.geometry != next {
                state.geometry = next;
                state.file_stale = true;
            }
        }
        Message::TogglePalette => {
            // A modal owns focus; don't stack the palette on top of it.
            if state.modal.is_some() && state.palette.is_none() {
                return;
            }
            state.palette = match state.palette {
                Some(_) => None,
                None => Some(CommandPalette::default()),
            };
        }
        Message::PaletteQueryChanged(q) => {
            if let Some(palette) = &mut state.palette {
                palette.query = q;
                palette.selected = 0;
                palette.scroll = 0;
            }
        }
        Message::PaletteSelectPrev => {
            let count = filtered_palette_count(state);
            let Some(palette) = &mut state.palette else {
                return;
            };
            if count == 0 {
                palette.selected = 0;
                palette.scroll = 0;
                return;
            }
            let last = count - 1;
            palette.selected = if palette.selected == 0 {
                last
            } else {
                palette.selected - 1
            };
            palette.follow_selection();
        }
        Message::PaletteSelectNext => {
            let count = filtered_palette_count(state);
            let Some(palette) = &mut state.palette else {
                return;
            };
            if count == 0 {
                palette.selected = 0;
                palette.scroll = 0;
                return;
            }
            let last = count - 1;
            palette.selected = if palette.selected >= last {
                0
            } else {
                palette.selected + 1
            };
            palette.follow_selection();
        }
        Message::PaletteScrollTo(row) => {
            if let Some(palette) = &mut state.palette {
                palette.scroll = row;
            }
        }
    }
}

/// Palette rows matching the current query, capped at `MAX_VISIBLE`. Zero when
/// the palette is closed, since a closed one filters nothing.
fn filtered_palette_count(state: &App) -> usize {
    let Some(palette) = &state.palette else {
        return 0;
    };
    let cmds = command_palette::build_commands(state);
    let filtered = command_palette::filter_commands(&cmds, &palette.query);
    filtered.len().min(command_palette::MAX_VISIBLE)
}

/// Turn a confirmed modal into its action (create/rename/delete).
/// Validation failures surface inline and keep the modal open.
fn confirm_modal(state: &mut App) {
    let Some(modal) = state.modal.take() else {
        return;
    };
    match modal {
        Modal::CreateProfile { name, .. } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                state.modal = Some(Modal::CreateProfile {
                    name,
                    error: Some("name cannot be empty".into()),
                });
                return;
            }
            let profile = Profile::snapshot(
                trimmed.to_string(),
                streams_to_save(state),
                current_default(state, StreamKind::Sink),
                current_default(state, StreamKind::Source),
                state.section_filter,
            );
            state.profiles.insert_or_replace(profile);
            state.profiles.active = Some(trimmed.to_string());
            state.pending = Pending::default();
            state.dirty = false;
            persist_state(state);
        }
        Modal::RenameProfile { old_name, name, .. } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                state.modal = Some(Modal::RenameProfile {
                    old_name,
                    name,
                    error: Some("name cannot be empty".into()),
                });
                return;
            }
            if trimmed == old_name {
                // No-op rename, just close.
                return;
            }
            if state.profiles.find(trimmed).is_some() {
                let error = Some(format!("a profile named '{trimmed}' already exists"));
                state.modal = Some(Modal::RenameProfile {
                    old_name,
                    name,
                    error,
                });
                return;
            }
            if state.profiles.rename(&old_name, trimmed.to_string()) {
                persist_state(state);
            }
        }
        Modal::DeleteProfile { name } => {
            let was_active = state.profiles.active.as_deref() == Some(name.as_str());
            if state.profiles.remove(&name) {
                if was_active {
                    state.pending = Pending::default();
                }
                ensure_active_profile(state);
                persist_state(state);
            }
        }
    }
}

/// Mark the active profile as having uncommitted changes. No-op when no
/// profile is active.
fn mark_dirty(state: &mut App) {
    if state.profiles.active.is_some() {
        state.dirty = true;
    }
}

/// Flush uncommitted state to disk. `dirty` folds live state into the active
/// profile before writing; `file_stale` alone leaves the profiles as they are.
fn autosave(state: &mut App) {
    if !state.dirty && !state.file_stale {
        return;
    }
    if state.dirty {
        snapshot_active_profile(state);
    }
    state.dirty = false;
    persist_state(state);
}

/// Fold live state (device settings + section filter) into the active
/// profile. No-op when no profile is active.
fn snapshot_active_profile(state: &mut App) {
    let Some(active_name) = state.profiles.active.clone() else {
        return;
    };
    let live = Profile::snapshot(
        active_name,
        streams_to_save(state),
        current_default(state, StreamKind::Sink),
        current_default(state, StreamKind::Source),
        state.section_filter,
    );
    let picked_sink = state.pending.picked_sink.take();
    let picked_source = state.pending.picked_source.take();
    if let Some(saved) = state.profiles.active_mut() {
        saved.merge_live(live);
        saved.default_sink = picked_sink.or(saved.default_sink.take());
        saved.default_source = picked_source.or(saved.default_source.take());
    }
}

/// The streams a profile is made from, the one to go by last: several can
/// belong to one app, and an idle row says less about it than what it is
/// playing. A notification sound says nothing about its app.
fn streams_to_save(state: &App) -> impl Iterator<Item = &AudioStream> {
    let of = |idle: bool| {
        state
            .streams
            .iter()
            .filter(move |(id, _)| state.tombstoned.contains(id) == idle)
            .map(|(_, s)| s)
            .filter(|s| !is_ephemeral(s))
    };
    of(true).chain(of(false))
}

/// Write window + profiles to disk. What fails is left stale, for the next
/// save to pick up. No-op when `store_path` is unset.
fn persist_state(state: &mut App) {
    state.file_stale = false;
    let Some(path) = state.store_path.as_deref() else {
        return;
    };
    let snapshot = store::State {
        window: state.geometry,
        profiles: state.profiles.clone(),
    };
    let Err(e) = store::save_to(path, &snapshot) else {
        state.save_error = None;
        return;
    };
    state.file_stale = true;
    let reason = root_cause(&e);
    // Once per reason, since a save that fails is tried again and again.
    if state.save_error.as_ref() != Some(&reason) {
        eprintln!("save state: {e:#}");
        state.save_error = Some(reason);
    }
}

/// What an error comes down to, without the steps that led there.
fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cause = e;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

/// `node.name` of the current system-default device of `kind`, or `None`.
fn current_default(state: &App, kind: StreamKind) -> Option<&str> {
    state
        .streams
        .values()
        .find(|s| s.kind == kind && s.is_default)
        .and_then(|s| s.node_name.as_deref())
}

/// Make device `id` the system default for its direction, and the active
/// profile's from the next save. No-op on the device that already is both.
fn make_default(state: &mut App, id: u32, kind: StreamKind, out: &mut Vec<Command>) {
    let Some(device) = state.streams.get(&id).filter(|s| s.kind == kind) else {
        return;
    };
    let Some(node_name) = device.node_name.clone() else {
        return;
    };
    // With the saved default away, another device stands in for it. Picking
    // that one changes nothing now, and everything once the saved one is back.
    let saved = state.profiles.active().and_then(|p| match kind {
        StreamKind::Sink => p.default_sink.as_deref(),
        _ => p.default_source.as_deref(),
    });
    if device.is_default && saved.is_none_or(|saved| saved == node_name) {
        return;
    }
    match kind {
        StreamKind::Sink => {
            state.pending.default_sink = None;
            state.pending.picked_sink = Some(node_name.clone());
            out.push(Command::SetDefaultSink { node_name });
        }
        StreamKind::Source => {
            state.pending.default_source = None;
            state.pending.picked_source = Some(node_name.clone());
            out.push(Command::SetDefaultSource { node_name });
        }
        StreamKind::Application => return,
    }
    mark_dirty(state);
}

/// Push `SetMute`, then re-assert `SetVolume` on unmute. Bluetooth AVRCP
/// sinks zero their device volume on mute and don't restore it on unmute,
/// so the re-assert snaps them back. Benign no-op elsewhere.
fn send_mute_reassert(out: &mut Vec<Command>, node_id: u32, mute: bool, volume: f32) {
    out.push(Command::SetMute { node_id, mute });
    if !mute {
        out.push(Command::SetVolume { node_id, volume });
    }
}

/// Set one sink's mute: flip the local flag, then push via
/// [`send_mute_reassert`]. Tombstoned nodes get the local flip only.
fn set_sink_mute(state: &mut App, id: u32, mute: bool, out: &mut Vec<Command>) {
    let tombstoned = state.tombstoned.contains(&id);
    let volume = state.streams.get_mut(&id).map(|s| {
        s.muted = mute;
        s.average_volume()
    });
    if tombstoned {
        return;
    }
    if let Some(volume) = volume {
        send_mute_reassert(out, id, mute, volume);
    }
}

/// Push every entry of the named profile onto live state. Unmatched
/// entries go into `state.pending` and apply when the stream connects.
fn apply_profile(state: &mut App, name: &str, out: &mut Vec<Command>) {
    // Flush in-flight changes to the previous profile first. Re-applying
    // the same profile is NOT a flush; it's a "revert to saved" gesture.
    if state.dirty
        && let Some(prev) = state.profiles.active.as_deref()
        && prev != name
    {
        autosave(state);
    }

    let Some(profile) = state.profiles.find(name).cloned() else {
        return;
    };

    let mut pending = Pending::default();

    for (node_name, settings) in &profile.sinks {
        if !apply_device_entry(state, StreamKind::Sink, node_name, settings, out) {
            pending.sinks.insert(node_name.clone(), *settings);
        }
    }

    for (node_name, settings) in &profile.sources {
        if !apply_device_entry(state, StreamKind::Source, node_name, settings, out) {
            pending.sources.insert(node_name.clone(), *settings);
        }
    }

    for (key, settings) in &profile.apps {
        let target = state.streams.iter().find_map(|(id, s)| {
            (matches!(s.kind, StreamKind::Application)
                && s.app_identity().as_deref() == Some(key.as_str()))
            .then_some(*id)
        });
        match target {
            Some(id) => apply_app_settings(state, id, settings, out),
            None => {
                pending.apps.insert(key.clone(), settings.clone());
            }
        }
    }

    if let Some(default_name) = profile.default_sink.as_deref() {
        let live = state.streams.values().any(|s| {
            matches!(s.kind, StreamKind::Sink) && s.node_name.as_deref() == Some(default_name)
        });
        if live {
            out.push(Command::SetDefaultSink {
                node_name: default_name.to_string(),
            });
        } else {
            pending.default_sink = Some(default_name.to_string());
        }
    }

    if let Some(default_name) = profile.default_source.as_deref() {
        let live = state.streams.values().any(|s| {
            matches!(s.kind, StreamKind::Source) && s.node_name.as_deref() == Some(default_name)
        });
        if live {
            out.push(Command::SetDefaultSource {
                node_name: default_name.to_string(),
            });
        } else {
            pending.default_source = Some(default_name.to_string());
        }
    }

    state.section_filter = profile.section_filter;
    state.pending = pending;
    state.profiles.active = Some(profile.name);
    state.dirty = false;
    persist_state(state);
}

/// Push a saved device preset (volume + mute) onto a live sink or source.
/// Direction-agnostic; devices carry no per-stream target.
fn apply_device_settings(
    state: &mut App,
    node_id: u32,
    settings: &DeviceSettings,
    out: &mut Vec<Command>,
) {
    let tombstoned = state.tombstoned.contains(&node_id);
    if let Some(s) = state.streams.get_mut(&node_id) {
        s.set_uniform_volume(settings.volume);
        s.muted = settings.muted;
    }
    if tombstoned {
        return;
    }
    // SetVolume, then SetMute with the unmute re-assert.
    out.push(Command::SetVolume {
        node_id,
        volume: settings.volume,
    });
    send_mute_reassert(out, node_id, settings.muted, settings.volume);
}

/// Apply one device entry of `kind`. Returns `true` if a matching live
/// stream took the settings, `false` so the caller can stash it in pending.
fn apply_device_entry(
    state: &mut App,
    kind: StreamKind,
    node_name: &str,
    settings: &DeviceSettings,
    out: &mut Vec<Command>,
) -> bool {
    let target = state.streams.iter().find_map(|(id, s)| {
        (s.kind == kind && s.node_name.as_deref() == Some(node_name)).then_some(*id)
    });
    match target {
        Some(id) => {
            apply_device_settings(state, id, settings, out);
            true
        }
        None => false,
    }
}

fn apply_app_settings(
    state: &mut App,
    node_id: u32,
    settings: &AppSettings,
    out: &mut Vec<Command>,
) {
    let tombstoned = state.tombstoned.contains(&node_id);
    if let Some(s) = state.streams.get_mut(&node_id) {
        s.set_uniform_volume(settings.volume);
        s.muted = settings.muted;
        s.target_sink_name = settings.target_sink_name.clone();
    }
    if tombstoned {
        return;
    }
    out.push(Command::SetVolume {
        node_id,
        volume: settings.volume,
    });
    out.push(Command::SetMute {
        node_id,
        mute: settings.muted,
    });
    out.push(Command::SetStreamTarget {
        node_id,
        sink_node_name: settings.target_sink_name.clone(),
    });
}

/// Rescale every member of a collapsed app row toward `target_cubic`,
/// preserving relative levels by multiplying each by
/// `target_cubic / master_old_cubic` (master = loudest member). When the
/// master is ~0 (all silent) write `target_cubic` to every member; members
/// clamp to `MAX_VOLUME`.
fn apply_group_volume(state: &mut App, members: &[u32], target_cubic: f32, out: &mut Vec<Command>) {
    let master_old_cubic = members
        .iter()
        .filter_map(|id| state.streams.get(id))
        .map(|s| linear_to_cubic(s.average_volume()))
        .fold(0.0_f32, f32::max);

    let plan: Vec<(u32, f32)> = if master_old_cubic > 1e-6 {
        let ratio = target_cubic / master_old_cubic;
        members
            .iter()
            .filter_map(|id| {
                state.streams.get(id).map(|s| {
                    let new_cubic =
                        (linear_to_cubic(s.average_volume()) * ratio).clamp(0.0, MAX_VOLUME);
                    (*id, cubic_to_linear(new_cubic))
                })
            })
            .collect()
    } else {
        let linear = cubic_to_linear(target_cubic);
        members.iter().map(|id| (*id, linear)).collect()
    };

    for (id, linear) in plan {
        if let Some(s) = state.streams.get_mut(&id) {
            s.set_uniform_volume(linear);
        }
        if state.tombstoned.contains(&id) {
            continue;
        }
        out.push(Command::SetVolume {
            node_id: id,
            volume: linear,
        });
    }
}

/// Toggle a collapsed app row's mute. If every member is muted, unmute
/// all; otherwise mute all. The unmute re-assert applies per member.
fn apply_group_mute(state: &mut App, members: &[u32], out: &mut Vec<Command>) {
    let all_muted = members
        .iter()
        .filter_map(|id| state.streams.get(id))
        .all(|s| s.muted);
    let new_muted = !all_muted;

    for &id in members {
        let avg = match state.streams.get_mut(&id) {
            Some(s) => {
                s.muted = new_muted;
                s.average_volume()
            }
            None => continue,
        };
        if state.tombstoned.contains(&id) {
            continue;
        }
        send_mute_reassert(out, id, new_muted, avg);
    }
}

/// Apply a per-stream output target to one app stream (or clear it when
/// `None`), then push the `target.object` write. Tombstoned rows get the
/// local update only; the reconnect path replays the pin.
fn set_app_target(
    state: &mut App,
    id: u32,
    target_sink_name: Option<&str>,
    out: &mut Vec<Command>,
) {
    if let Some(s) = state.streams.get_mut(&id) {
        s.target_sink_name = target_sink_name.map(str::to_string);
    }
    if state.tombstoned.contains(&id) {
        return;
    }
    out.push(Command::SetStreamTarget {
        node_id: id,
        sink_node_name: target_sink_name.map(str::to_string),
    });
}

/// Apply `target_sink_name` (or clear when `None`) to every member of a
/// collapsed app row.
fn apply_group_target(
    state: &mut App,
    members: &[u32],
    target_sink_name: Option<&str>,
    out: &mut Vec<Command>,
) {
    for &id in members {
        set_app_target(state, id, target_sink_name, out);
    }
}

/// Apply any matching `pending` entry to a freshly-added stream and remove
/// it, so a later reconnect doesn't reapply stale state.
fn consume_pending_for_stream(state: &mut App, stream_id: u32, out: &mut Vec<Command>) {
    if state.pending.is_empty() {
        return;
    }
    let Some(stream) = state.streams.get(&stream_id) else {
        return;
    };
    match stream.kind {
        StreamKind::Sink => {
            let Some(node_name) = stream.node_name.clone() else {
                return;
            };
            if let Some(settings) = state.pending.sinks.remove(&node_name) {
                apply_device_settings(state, stream_id, &settings, out);
            }
            if state.pending.default_sink.as_deref() == Some(node_name.as_str()) {
                state.pending.default_sink = None;
                out.push(Command::SetDefaultSink { node_name });
            }
        }
        StreamKind::Source => {
            let Some(node_name) = stream.node_name.clone() else {
                return;
            };
            if let Some(settings) = state.pending.sources.remove(&node_name) {
                apply_device_settings(state, stream_id, &settings, out);
            }
            if state.pending.default_source.as_deref() == Some(node_name.as_str()) {
                state.pending.default_source = None;
                out.push(Command::SetDefaultSource { node_name });
            }
        }
        StreamKind::Application => {
            let Some(key) = stream.app_identity() else {
                return;
            };
            if let Some(settings) = state.pending.apps.remove(&key) {
                apply_app_settings(state, stream_id, &settings, out);
            }
        }
    }
}

/// Take the row of a stream that is gone off the strip, or leave it idle.
/// Sinks and sources drop immediately on unplug. App streams stay unless they
/// are ephemeral event sounds, which would litter the list with ghosts.
fn close_stream(state: &mut App, id: u32) {
    let stays = state
        .streams
        .get(&id)
        .is_some_and(|s| matches!(s.kind, StreamKind::Application) && !is_ephemeral(s));
    if stays {
        state.tombstoned.insert(id);
    } else {
        remove_row(state, id);
    }
}

/// Close every stream, noting how the app streams were when last seen.
fn lose_streams(state: &mut App) {
    let live: Vec<u32> = state
        .streams
        .keys()
        .copied()
        .filter(|id| !state.tombstoned.contains(id))
        .collect();
    for id in live {
        close_stream(state, id);
        if state.tombstoned.contains(&id)
            && let Some(row) = state.streams.get(&id)
        {
            state.lost.insert(id, row.clone());
        }
    }
}

/// Forget everything about a row, returning what it showed.
fn remove_row(state: &mut App, id: u32) -> Option<AudioStream> {
    state.tombstoned.remove(&id);
    state.lost.remove(&id);
    state.app_order.remove(&id);
    state.streams.remove(&id)
}

/// What an idle row leaves to the stream that takes its place. The stream keeps
/// what it came with wherever this holds `None`.
#[derive(Default)]
struct Handover {
    volume: Option<f32>,
    muted: Option<bool>,
    /// The sink to pin to, the inner `None` being no pin.
    target: Option<Option<String>>,
    /// The row's place in the strip.
    seq: Option<u64>,
}

/// Remove the idle row that `s` is the return of, so the app has one row and
/// not two, and say what `s` takes over from it.
///
/// A stream that closed is not the one that comes back, so it takes over what
/// the row shows, and in-session edits beat PipeWire's restore. A stream that
/// went out of sight with the connection is, and has its settings already. It
/// takes over only what was changed on the row since, and its pin, which the
/// session manager does not remember.
///
/// Ephemeral streams (libcanberra pings) take over nothing: they share
/// app_identity with the parent app, so a notification fired while a tab is
/// idle would wipe the idle row, then close and leave the user with no row.
fn take_over_idle_row(state: &mut App, s: &AudioStream) -> Handover {
    let Some(key) = s.app_identity() else {
        return Handover::default();
    };
    if is_ephemeral(s) || is_playing(state, s.id, &key) {
        return Handover::default();
    }
    let seq = |state: &App, id: u32| state.app_order.get(&id).copied();
    let mut rows: Vec<u32> = state
        .streams
        .values()
        .filter(|row| state.tombstoned.contains(&row.id))
        .filter(|row| row.app_identity().as_ref() == Some(&key))
        .map(|row| row.id)
        .collect();
    rows.sort_by_key(|&id| seq(state, id));

    // Every stream out of sight has a row to come back to. Its id tells which,
    // unless PipeWire was restarted and handed out new ones.
    let lost = rows
        .iter()
        .filter_map(|&id| Some((id, state.lost.get(&id)?)))
        .min_by_key(|(_, seen)| seen.id != s.id)
        .map(|(id, seen)| (id, seen.clone()));
    if let Some((id, seen)) = lost {
        let seq = seq(state, id);
        let Some(row) = remove_row(state, id) else {
            return Handover::default();
        };
        return Handover {
            volume: (row.channel_volumes != seen.channel_volumes).then(|| row.average_volume()),
            muted: (row.muted != seen.muted).then_some(row.muted),
            target: (row.target_sink_name.is_some() || seen.target_sink_name.is_some())
                .then_some(row.target_sink_name),
            seq,
        };
    }

    let seq = rows.iter().find_map(|&id| seq(state, id));
    let closed: Vec<AudioStream> = rows
        .into_iter()
        .filter_map(|id| remove_row(state, id))
        .collect();
    let Some(row) = closed.into_iter().next() else {
        return Handover::default();
    };
    // Its stream may have closed before it had a volume or a mute to leave.
    let known = !row.channel_volumes.is_empty();
    Handover {
        volume: known.then(|| row.average_volume()),
        muted: (known || row.muted).then_some(row.muted),
        // Only a pin. Leaving the lack of one would clear the route the stream
        // came back with.
        target: row.target_sink_name.map(Some),
        seq,
    }
}

/// Give stream `id` what it takes over from its idle row. Applied locally too,
/// so the window does not wait for the echo.
fn apply_handover(state: &mut App, id: u32, handover: Handover, out: &mut Vec<Command>) {
    let Some(s) = state.streams.get_mut(&id) else {
        return;
    };
    if let Some(volume) = handover.volume {
        s.set_uniform_volume(volume);
        out.push(Command::SetVolume {
            node_id: id,
            volume,
        });
    }
    if let Some(mute) = handover.muted {
        s.muted = mute;
        out.push(Command::SetMute { node_id: id, mute });
    }
    if let Some(target) = handover.target {
        s.target_sink_name = target.clone();
        out.push(Command::SetStreamTarget {
            node_id: id,
            sink_node_name: target,
        });
    }
}

/// Clear node id `id`, which a new stream has been given, of an idle row. The
/// row moves if its app can still come back to it. Ids are handed out from the
/// bottom, so it goes to the top of the range.
fn make_room_for(state: &mut App, id: u32) {
    if !state.tombstoned.contains(&id) {
        return;
    }
    let seq = state.app_order.get(&id).copied();
    let seen = state.lost.get(&id).cloned();
    let row = remove_row(state, id);
    let Some(mut row) = row.filter(|row| row.app_identity().is_some()) else {
        return;
    };
    let Some(free) = (0..u32::MAX)
        .rev()
        .find(|free| !state.streams.contains_key(free))
    else {
        return;
    };
    row.id = free;
    state.streams.insert(free, row);
    state.tombstoned.insert(free);
    if let Some(seq) = seq {
        state.app_order.insert(free, seq);
    }
    if let Some(seen) = seen {
        state.lost.insert(free, seen);
    }
}

/// Whether stream `id` is live and already known to belong to app `key`.
fn is_playing(state: &App, id: u32, key: &str) -> bool {
    !state.tombstoned.contains(&id)
        && state
            .streams
            .get(&id)
            .and_then(AudioStream::app_identity)
            .is_some_and(|known| known == key)
}

/// True for short-lived event sounds (libcanberra Notification/Event/Alarm
/// pings), which skip the tombstone grace window.
pub fn is_ephemeral(s: &AudioStream) -> bool {
    matches!(
        s.media_role.as_deref(),
        Some("Event") | Some("Notification") | Some("Alarm")
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// Reduce one message, dropping the commands it asks for. Most tests are
    /// about what the reduce did to the state, not what it told the server.
    fn update(state: &mut App, message: Message) {
        super::update(state, message, &mut Vec::new());
    }

    /// Reduce one message and hand back the commands it pushed, for the tests
    /// that are about exactly that.
    fn commands_for(state: &mut App, message: Message) -> Vec<Command> {
        let mut out = Vec::new();
        super::update(state, message, &mut out);
        out
    }

    /// A fitted window resizes itself on exactly the messages this names, so
    /// the list is the difference between the window following the user and
    /// the window moving on its own.
    #[test]
    fn only_the_users_own_changes_to_the_column_set_move_the_window() {
        assert!(Message::GroupToggleExpanded("app:x".into()).changes_columns());
        assert!(Message::ToggleSection(Section::Apps).changes_columns());

        // A stream starting or stopping is the world moving, not the user.
        assert!(!Message::Worker(Box::new(WorkerEvent::StreamRemoved(1))).changes_columns());
        assert!(!Message::MprisChanged.changes_columns());
        // Nor is anything that leaves the column set alone.
        for m in [
            Message::MuteToggled(1),
            Message::VolumeChanged(1, 0.5),
            Message::MuteAllToggled,
            Message::MakeDefault(1),
            Message::ResetAllStreamTargets,
            Message::AutoSaveTick,
            Message::TogglePalette,
        ] {
            assert!(!m.changes_columns(), "{m:?} should not move the window");
        }
    }

    fn app_stream(id: u32) -> AudioStream {
        AudioStream {
            name: format!("stream-{id}"),
            ..crate::domain::sample_stream(id, StreamKind::Application)
        }
    }

    #[test]
    fn app_identity_prefers_app_id_over_binary() {
        let mut s = app_stream(1);
        s.app_id = Some("com.spotify.Client".into());
        s.binary = Some("spotify".into());
        assert_eq!(s.app_identity().as_deref(), Some("app:com.spotify.Client"));
    }

    #[test]
    fn app_identity_falls_back_to_binary_then_none() {
        let mut s = app_stream(1);
        s.binary = Some("firefox".into());
        assert_eq!(s.app_identity().as_deref(), Some("bin:firefox"));

        let bare = app_stream(2);
        assert_eq!(bare.app_identity(), None);
    }

    #[test]
    fn app_identity_is_none_for_sinks() {
        let mut s = app_stream(1);
        s.kind = StreamKind::Sink;
        s.app_id = Some("com.spotify.Client".into());
        assert_eq!(s.app_identity(), None);
    }

    #[test]
    fn ephemeral_detects_libcanberra_roles() {
        for role in ["Event", "Notification", "Alarm"] {
            let mut s = app_stream(1);
            s.media_role = Some(role.into());
            assert!(is_ephemeral(&s), "expected {role} ephemeral");
        }
        let mut music = app_stream(1);
        music.media_role = Some("Music".into());
        assert!(!is_ephemeral(&music));
        let unset = app_stream(1);
        assert!(!is_ephemeral(&unset));
    }

    fn boot_state() -> App {
        App {
            streams: BTreeMap::new(),
            tombstoned: HashSet::new(),
            lost: BTreeMap::new(),
            expanded_groups: HashSet::new(),
            app_order: BTreeMap::new(),
            app_seq: 0,
            offline: false,
            profiles: ProfileStore::default(),
            pending: Pending::default(),
            modal: None,
            dirty: false,
            geometry: Geometry::default(),
            file_stale: false,
            save_error: None,
            load_error: None,
            store_path: None,
            palette: None,
            section_filter: SectionFilter::default(),
        }
    }

    #[test]
    fn stream_removed_for_app_stream_tombstones_instead_of_dropping() {
        let mut state = boot_state();
        let s = app_stream(42);
        state.streams.insert(s.id, s);

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamRemoved(42))),
        );
        assert!(state.tombstoned.contains(&42));
        assert!(state.streams.contains_key(&42));
    }

    #[test]
    fn stream_removed_for_ephemeral_app_stream_drops_immediately() {
        let mut state = boot_state();
        let mut s = app_stream(42);
        s.media_role = Some("Event".into());
        state.streams.insert(s.id, s);

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamRemoved(42))),
        );
        assert!(!state.tombstoned.contains(&42));
        assert!(!state.streams.contains_key(&42));
    }

    #[test]
    fn fresh_stream_evicts_matching_tombstone() {
        let mut state = boot_state();
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        state.streams.insert(old.id, old);
        state.tombstoned.insert(10);

        let mut fresh = app_stream(11);
        fresh.binary = Some("firefox".into());
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(fresh))),
        );

        assert!(!state.streams.contains_key(&10));
        assert!(!state.tombstoned.contains(&10));
        assert!(state.streams.contains_key(&11));
    }

    /// PipeWire hands a closed stream's id to whatever comes next. The idle row
    /// is not that newcomer, so it stays, along with its place in the strip.
    #[test]
    fn an_idle_row_survives_its_id_going_to_something_else() {
        let mut newcomer_app = app_stream(10);
        newcomer_app.binary = Some("mpv".into());
        let mut ping = app_stream(10);
        ping.binary = Some("firefox".into());
        ping.media_role = Some("Notification".into());

        for newcomer in [newcomer_app, ping, sink_stream(10, "alsa_output.usb")] {
            let what = format!("{:?} {:?}", newcomer.kind, newcomer.media_role);
            let mut state = boot_state();
            let mut firefox = app_stream(10);
            firefox.binary = Some("firefox".into());
            for event in [
                WorkerEvent::StreamAdded(firefox),
                WorkerEvent::StreamRemoved(10),
            ] {
                update(&mut state, Message::Worker(Box::new(event)));
            }
            update(&mut state, Message::VolumeChanged(10, 0.5));
            let placed = state.app_order[&10];

            update(
                &mut state,
                Message::Worker(Box::new(WorkerEvent::StreamAdded(newcomer.clone()))),
            );

            assert_eq!(state.streams[&10], newcomer, "{what}");
            assert!(!state.tombstoned.contains(&10), "{what}");
            let idle: Vec<u32> = state.tombstoned.iter().copied().collect();
            let [idle] = idle[..] else {
                panic!("{what}: one idle row, not {idle:?}");
            };
            let row = &state.streams[&idle];
            assert_eq!(row.id, idle, "{what}");
            assert_eq!(row.binary.as_deref(), Some("firefox"), "{what}");
            assert!((row.average_volume() - 0.125).abs() < 1e-6, "{what}");
            assert_eq!(state.app_order.get(&idle), Some(&placed), "{what}");
        }
    }

    /// Nothing can be recognised as the return of a stream that never said what
    /// app it was. Its row is not worth more than the id it sits on, or one that
    /// plays now and then would leave another row behind each time.
    #[test]
    fn a_nameless_idle_row_gives_way_to_whatever_takes_its_id() {
        let mut state = boot_state();
        for _ in 0..3 {
            for event in [
                WorkerEvent::StreamAdded(app_stream(10)),
                WorkerEvent::StreamRemoved(10),
            ] {
                update(&mut state, Message::Worker(Box::new(event)));
            }
        }
        assert_eq!(state.streams.len(), 1);
        assert_eq!(state.app_order.len(), 1);
    }

    /// An app can get the very id it had back. It is a new stream all the same,
    /// so what was set while the row was idle has to reach it.
    #[test]
    fn a_stream_given_its_old_id_back_still_inherits() {
        let mut state = boot_state();
        let mut firefox = app_stream(10);
        firefox.binary = Some("firefox".into());
        for event in [
            WorkerEvent::StreamAdded(firefox.clone()),
            WorkerEvent::StreamRemoved(10),
        ] {
            update(&mut state, Message::Worker(Box::new(event)));
        }
        update(&mut state, Message::VolumeChanged(10, 0.5));

        let commands = commands_for(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(firefox))),
        );

        assert!(
            commands.contains(&Command::SetVolume {
                node_id: 10,
                volume: 0.125
            }),
            "{commands:?}"
        );
        assert_eq!(state.streams.len(), 1);
        assert!(state.tombstoned.is_empty());
        assert_eq!(state.app_order.len(), 1);
    }

    /// A stream has no volume until the session manager gives it one, and can
    /// close before that. Its row knows of nothing to pass on.
    #[test]
    fn a_volume_that_was_never_known_is_not_passed_on() {
        for id in [10, 11] {
            let mut state = boot_state();
            let mut game = app_stream(10);
            game.binary = Some("game".into());
            game.channel_volumes.clear();
            for event in [
                WorkerEvent::StreamAdded(game.clone()),
                WorkerEvent::StreamRemoved(10),
            ] {
                update(&mut state, Message::Worker(Box::new(event)));
            }

            game.id = id;
            let back = Message::Worker(Box::new(WorkerEvent::StreamAdded(game.clone())));
            assert_eq!(commands_for(&mut state, back), [], "back as {id}");
            assert_eq!(state.streams[&id], game);

            // What is set on the row is known, whatever the stream had.
            update(
                &mut state,
                Message::Worker(Box::new(WorkerEvent::StreamRemoved(id))),
            );
            update(&mut state, Message::MuteToggled(id));
            let back = Message::Worker(Box::new(WorkerEvent::StreamAdded(game)));
            let mute = Command::SetMute {
                node_id: id,
                mute: true,
            };
            assert_eq!(commands_for(&mut state, back), [mute], "back as {id}");
        }
    }

    #[test]
    fn reconnect_inherits_tombstoned_slider_volume() {
        let mut state = boot_state();
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        old.channel_volumes = vec![0.9, 0.9];
        old.muted = true;
        state.streams.insert(old.id, old);
        state.tombstoned.insert(10);

        let mut fresh = app_stream(11);
        fresh.binary = Some("firefox".into());
        fresh.channel_volumes = vec![0.2, 0.2];
        fresh.muted = false;
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(fresh))),
        );

        let live = state.streams.get(&11).expect("fresh row");
        assert!((live.average_volume() - 0.9).abs() < 1e-6);
        assert!(live.muted);
    }

    /// A closed stream's row waits for the app to come back. Another stream of
    /// the same app that was playing all along is not it coming back.
    #[test]
    fn an_update_to_a_live_stream_leaves_a_closed_sibling_alone() {
        let mut state = boot_state();
        for (id, volume) in [(10, 0.1), (11, 1.0)] {
            let mut s = app_stream(id);
            s.binary = Some("firefox".into());
            s.set_uniform_volume(volume);
            update(
                &mut state,
                Message::Worker(Box::new(WorkerEvent::StreamAdded(s))),
            );
        }
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamRemoved(10))),
        );

        update(&mut state, Message::MuteToggled(11));
        let echo = state.streams[&11].clone();
        let commands = commands_for(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamUpdated(echo))),
        );

        assert!(commands.is_empty(), "{commands:?}");
        let live = &state.streams[&11];
        assert!(live.muted);
        assert!((live.average_volume() - 1.0).abs() < 1e-6);
        assert!(state.tombstoned.contains(&10), "the idle row stays");
    }

    /// Streams of one app, told apart by their channels.
    fn firefox(id: u32, channels: [f32; 2], muted: bool) -> AudioStream {
        let mut s = app_stream(id);
        s.binary = Some("firefox".into());
        s.channel_volumes = channels.to_vec();
        s.muted = muted;
        s
    }

    /// The streams behind a lost connection played on, or were restored by the
    /// session manager. Either way they have the settings they should have, and
    /// the rows are only what was last seen of them.
    #[test]
    fn a_lost_connection_changes_nothing_about_the_streams_behind_it() {
        let loud = firefox(10, [1.0, 0.2], false);
        let quiet = firefox(11, [0.1, 0.1], true);
        // The same ids when PipeWire was up all along, others when it was not.
        for (loud_id, quiet_id) in [(10, 11), (11, 10), (30, 31)] {
            let mut state = boot_state();
            for event in [
                WorkerEvent::StreamAdded(sink_stream(1, "alsa_output.usb")),
                WorkerEvent::StreamAdded(loud.clone()),
                WorkerEvent::StreamAdded(quiet.clone()),
                WorkerEvent::Disconnected,
            ] {
                update(&mut state, Message::Worker(Box::new(event)));
            }
            assert!(!state.streams.contains_key(&1), "a device goes at once");
            assert_eq!(state.tombstoned.len(), 2, "the apps wait");

            let mut loud = loud.clone();
            let mut quiet = quiet.clone();
            (loud.id, quiet.id) = (loud_id, quiet_id);
            for event in [
                WorkerEvent::Connected,
                WorkerEvent::StreamAdded(loud.clone()),
                WorkerEvent::StreamAdded(quiet.clone()),
            ] {
                let commands = commands_for(&mut state, Message::Worker(Box::new(event)));
                assert_eq!(commands, [], "back as {loud_id} and {quiet_id}");
            }
            assert_eq!(state.streams[&loud_id], loud);
            assert_eq!(state.streams[&quiet_id], quiet);
            assert_eq!(state.streams.len(), 2);
            assert!(state.tombstoned.is_empty());
        }
    }

    /// What was changed while there was no connection reaches the stream it was
    /// changed on, and nothing else does.
    #[test]
    fn a_change_made_without_a_connection_is_carried_over_on_its_own() {
        let mut state = boot_state();
        let (one, two) = (
            firefox(10, [1.0, 0.2], false),
            firefox(11, [0.1, 0.1], false),
        );
        for event in [
            WorkerEvent::StreamAdded(one.clone()),
            WorkerEvent::StreamAdded(two.clone()),
            WorkerEvent::Disconnected,
        ] {
            update(&mut state, Message::Worker(Box::new(event)));
        }
        update(&mut state, Message::MuteToggled(11));

        let mut commands = Vec::new();
        for stream in [one, two] {
            commands.extend(commands_for(
                &mut state,
                Message::Worker(Box::new(WorkerEvent::StreamAdded(stream))),
            ));
        }
        let mute = Command::SetMute {
            node_id: 11,
            mute: true,
        };
        assert_eq!(commands, [mute]);
        assert_eq!(state.streams[&10].channel_volumes, [1.0, 0.2]);
    }

    /// The session manager remembers volumes but not a pin made here, so a pin
    /// has to be put back, and one taken off meanwhile has to stay off.
    #[test]
    fn a_pin_is_put_back_after_a_lost_connection() {
        for unpinned in [false, true] {
            let mut state = boot_state();
            let mut s = firefox(10, [1.0, 0.2], false);
            s.target_sink_name = Some("alsa_output.usb".into());
            for event in [WorkerEvent::StreamAdded(s), WorkerEvent::Disconnected] {
                update(&mut state, Message::Worker(Box::new(event)));
            }
            if unpinned {
                update(&mut state, Message::ClearStreamTarget(10));
            }

            let back = WorkerEvent::StreamAdded(firefox(30, [1.0, 0.2], false));
            let target = (!unpinned).then(|| "alsa_output.usb".to_string());
            let pin = Command::SetStreamTarget {
                node_id: 30,
                sink_node_name: target.clone(),
            };
            let commands = commands_for(&mut state, Message::Worker(Box::new(back)));
            assert_eq!(commands, [pin], "unpinned: {unpinned}");
            assert_eq!(state.streams[&30].target_sink_name, target);
        }
    }

    /// A tab that was closed before the connection went is still closed after
    /// it. The one that was playing comes back to its own row.
    #[test]
    fn a_closed_stream_stays_closed_across_a_lost_connection() {
        let mut state = boot_state();
        let playing = firefox(11, [1.0, 1.0], false);
        for event in [
            WorkerEvent::StreamAdded(firefox(10, [0.3, 0.3], true)),
            WorkerEvent::StreamAdded(playing.clone()),
            WorkerEvent::StreamRemoved(10),
            WorkerEvent::Disconnected,
        ] {
            update(&mut state, Message::Worker(Box::new(event)));
        }

        let back = Message::Worker(Box::new(WorkerEvent::StreamAdded(playing.clone())));
        assert_eq!(commands_for(&mut state, back), []);
        assert_eq!(state.streams[&11], playing);
        assert_eq!(state.tombstoned, HashSet::from([10]));
    }

    /// What app a stream belongs to can arrive after the stream itself, and
    /// the row it reclaims is only known then.
    #[test]
    fn a_stream_that_learns_its_app_late_still_reclaims_the_idle_row() {
        let mut state = boot_state();
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        old.set_uniform_volume(0.3);
        state.streams.insert(10, old);
        state.tombstoned.insert(10);

        let mut fresh = app_stream(11);
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(fresh.clone()))),
        );
        assert!(state.streams.contains_key(&10), "nothing to match on yet");

        fresh.binary = Some("firefox".into());
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamUpdated(fresh))),
        );
        assert!(!state.streams.contains_key(&10));
        assert!((state.streams[&11].average_volume() - 0.3).abs() < 1e-6);
    }

    #[test]
    fn volume_changed_on_tombstoned_row_updates_local_only() {
        let mut state = boot_state();
        let mut s = app_stream(10);
        s.channel_volumes = vec![0.5, 0.5];
        state.streams.insert(s.id, s);
        state.tombstoned.insert(10);

        update(&mut state, Message::VolumeChanged(10, 1.0));
        let row = state.streams.get(&10).expect("row");
        assert!((row.average_volume() - 1.0).abs() < 1e-6);
        assert!(state.tombstoned.contains(&10));
    }

    #[test]
    fn mute_toggled_on_tombstoned_row_flips_local_only() {
        let mut state = boot_state();
        let mut s = app_stream(10);
        s.muted = false;
        state.streams.insert(s.id, s);
        state.tombstoned.insert(10);

        update(&mut state, Message::MuteToggled(10));
        assert!(state.streams.get(&10).expect("row").muted);
        assert!(state.tombstoned.contains(&10));
    }

    #[test]
    fn fresh_stream_without_identity_leaves_tombstone_alone() {
        let mut state = boot_state();
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        state.streams.insert(old.id, old);
        state.tombstoned.insert(10);

        let fresh = app_stream(11);
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(fresh))),
        );

        assert!(state.streams.contains_key(&10));
        assert!(state.tombstoned.contains(&10));
        assert!(state.streams.contains_key(&11));
    }

    #[test]
    fn ephemeral_arrival_does_not_evict_matching_tombstone() {
        // Regression: a ping from the same app must not evict the idle row.
        let mut state = boot_state();
        let mut idle = app_stream(10);
        idle.binary = Some("chrome".into());
        state.streams.insert(idle.id, idle);
        state.tombstoned.insert(10);

        let mut ping = app_stream(11);
        ping.binary = Some("chrome".into());
        ping.media_role = Some("Notification".into());
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(ping))),
        );

        assert!(
            state.streams.contains_key(&10),
            "ephemeral arrival must not evict the idle row",
        );
        assert!(state.tombstoned.contains(&10));
        assert!(state.streams.contains_key(&11));
    }

    #[test]
    fn app_order_assigned_on_first_sight_and_stable_across_updates() {
        let mut state = boot_state();
        let mut spotify = app_stream(50);
        spotify.binary = Some("spotify".into());
        let mut helium = app_stream(80);
        helium.binary = Some("helium".into());

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(spotify.clone()))),
        );
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(helium.clone()))),
        );

        let spotify_seq = state.app_order.get(&50).copied().expect("spotify seq");
        let helium_seq = state.app_order.get(&80).copied().expect("helium seq");
        assert!(spotify_seq < helium_seq, "spotify saw first → lower seq");

        // A Props update must not bump the seq.
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamUpdated(spotify))),
        );
        assert_eq!(state.app_order.get(&50).copied(), Some(spotify_seq));
    }

    #[test]
    fn reclaim_preserves_app_order_seq() {
        // A reclaimed row under a new node id must keep its slot, not
        // mint a fresh (highest) seq and jump past later rows.
        let mut state = boot_state();
        let mut spotify = app_stream(50);
        spotify.binary = Some("spotify".into());
        let mut helium = app_stream(80);
        helium.binary = Some("helium".into());

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(spotify))),
        );
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(helium))),
        );
        let original_spotify_seq = state.app_order[&50];
        let helium_seq = state.app_order[&80];

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamRemoved(50))),
        );
        assert!(state.tombstoned.contains(&50));

        // Resume under a new node id; eviction reclaims the slot.
        let mut spotify_v2 = app_stream(120);
        spotify_v2.binary = Some("spotify".into());
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(spotify_v2))),
        );

        assert!(!state.streams.contains_key(&50));
        assert!(!state.app_order.contains_key(&50));
        assert_eq!(
            state.app_order.get(&120).copied(),
            Some(original_spotify_seq)
        );
        assert!(
            state.app_order[&120] < helium_seq,
            "reclaimed row keeps its slot"
        );
    }

    #[test]
    fn ephemeral_removal_clears_app_order_entry() {
        let mut state = boot_state();
        let mut ping = app_stream(20);
        ping.binary = Some("dunst".into());
        ping.media_role = Some("Event".into());
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(ping))),
        );
        assert!(state.app_order.contains_key(&20));

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamRemoved(20))),
        );
        assert!(!state.app_order.contains_key(&20));
    }

    fn sink_stream(id: u32, node_name: &str) -> AudioStream {
        let mut s = app_stream(id);
        s.kind = StreamKind::Sink;
        s.node_name = Some(node_name.into());
        s
    }

    #[test]
    fn set_stream_target_pins_to_clicked_sink() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        state
            .streams
            .insert(200, sink_stream(200, "bluez_output.headset"));
        state.streams.insert(10, app_stream(10));

        update(
            &mut state,
            Message::SetStreamTarget {
                app_id: 10,
                sink_id: 100,
            },
        );
        assert_eq!(
            state.streams.get(&10).unwrap().target_sink_name.as_deref(),
            Some("alsa_output.usb"),
        );

        update(
            &mut state,
            Message::SetStreamTarget {
                app_id: 10,
                sink_id: 200,
            },
        );
        assert_eq!(
            state.streams.get(&10).unwrap().target_sink_name.as_deref(),
            Some("bluez_output.headset"),
        );
    }

    #[test]
    fn clear_stream_target_unpins_to_follow_default() {
        let mut state = boot_state();
        let mut s = app_stream(10);
        s.target_sink_name = Some("alsa_output.usb".into());
        state.streams.insert(10, s);

        update(&mut state, Message::ClearStreamTarget(10));
        assert_eq!(state.streams.get(&10).unwrap().target_sink_name, None);
    }

    #[test]
    fn reset_all_stream_targets_clears_every_pin() {
        let mut state = boot_state();
        let mut a = app_stream(10);
        a.target_sink_name = Some("alsa_output.usb".into());
        let mut b = app_stream(11);
        b.target_sink_name = Some("bluez_output.headset".into());
        let untouched_app = app_stream(12);
        let mut sink = app_stream(100);
        sink.kind = StreamKind::Sink;
        sink.node_name = Some("alsa_output.usb".into());
        state.streams.insert(10, a);
        state.streams.insert(11, b);
        state.streams.insert(12, untouched_app);
        state.streams.insert(100, sink);

        update(&mut state, Message::ResetAllStreamTargets);

        assert_eq!(state.streams.get(&10).unwrap().target_sink_name, None);
        assert_eq!(state.streams.get(&11).unwrap().target_sink_name, None);
        assert_eq!(state.streams.get(&12).unwrap().target_sink_name, None);
        assert!(state.streams.contains_key(&100));
    }

    #[test]
    fn reset_all_stream_targets_clears_tombstoned_staged_pin() {
        let mut state = boot_state();
        let mut s = app_stream(10);
        s.target_sink_name = Some("alsa_output.usb".into());
        state.streams.insert(10, s);
        state.tombstoned.insert(10);

        update(&mut state, Message::ResetAllStreamTargets);

        assert_eq!(state.streams.get(&10).unwrap().target_sink_name, None);
        assert!(state.tombstoned.contains(&10));
    }

    #[test]
    fn clear_stream_target_on_tombstoned_row_updates_local_only() {
        let mut state = boot_state();
        let mut s = app_stream(10);
        s.target_sink_name = Some("alsa_output.usb".into());
        state.streams.insert(10, s);
        state.tombstoned.insert(10);

        update(&mut state, Message::ClearStreamTarget(10));
        assert_eq!(state.streams.get(&10).unwrap().target_sink_name, None);
        assert!(state.tombstoned.contains(&10));
    }

    #[test]
    fn set_stream_target_on_tombstoned_row_updates_local_only() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut s = app_stream(10);
        s.binary = Some("firefox".into());
        state.streams.insert(10, s);
        state.tombstoned.insert(10);

        update(
            &mut state,
            Message::SetStreamTarget {
                app_id: 10,
                sink_id: 100,
            },
        );
        assert_eq!(
            state.streams.get(&10).unwrap().target_sink_name.as_deref(),
            Some("alsa_output.usb"),
        );
        assert!(state.tombstoned.contains(&10));
    }

    #[test]
    fn reconnect_inherits_tombstoned_target_pin() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        old.target_sink_name = Some("alsa_output.usb".into());
        state.streams.insert(old.id, old);
        state.tombstoned.insert(10);

        let mut fresh = app_stream(11);
        fresh.binary = Some("firefox".into());
        fresh.target_sink_name = None;
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(fresh))),
        );

        let live = state.streams.get(&11).expect("fresh row");
        assert_eq!(
            live.target_sink_name.as_deref(),
            Some("alsa_output.usb"),
            "tombstoned target should be replayed onto the fresh Node",
        );
    }

    #[test]
    fn set_stream_target_does_nothing_for_unknown_sink() {
        let mut state = boot_state();
        state.streams.insert(10, app_stream(10));

        update(
            &mut state,
            Message::SetStreamTarget {
                app_id: 10,
                sink_id: 999,
            },
        );
        assert_eq!(state.streams.get(&10).unwrap().target_sink_name, None);
    }

    fn profile_with(
        name: &str,
        sinks: &[(&str, f32, bool)],
        apps: &[(&str, f32, bool, Option<&str>)],
        default_sink: Option<&str>,
    ) -> Profile {
        let mut p = Profile {
            name: name.into(),
            default_sink: default_sink.map(str::to_string),
            ..Profile::default()
        };
        for (n, v, m) in sinks {
            p.sinks.insert(
                (*n).into(),
                DeviceSettings {
                    volume: *v,
                    muted: *m,
                },
            );
        }
        for (k, v, m, t) in apps {
            p.apps.insert(
                (*k).into(),
                AppSettings {
                    volume: *v,
                    muted: *m,
                    target_sink_name: t.map(|s| s.to_string()),
                },
            );
        }
        p
    }

    #[test]
    fn apply_profile_writes_volume_mute_routing_to_live_streams() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut app = app_stream(10);
        app.binary = Some("firefox".into());
        state.streams.insert(10, app);

        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[("alsa_output.usb", 0.7, true)],
            &[("bin:firefox", 0.4, true, Some("alsa_output.usb"))],
            None,
        ));

        update(&mut state, Message::ApplyProfile("Work".into()));

        let sink = state.streams.get(&100).unwrap();
        assert!((sink.average_volume() - 0.7).abs() < 1e-6);
        assert!(sink.muted);

        let app = state.streams.get(&10).unwrap();
        assert!((app.average_volume() - 0.4).abs() < 1e-6);
        assert!(app.muted);
        assert_eq!(app.target_sink_name.as_deref(), Some("alsa_output.usb"));

        assert!(state.pending.is_empty());
        assert_eq!(state.profiles.active.as_deref(), Some("Work"));
    }

    #[test]
    fn apply_profile_stages_unmatched_entries_in_pending() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut firefox = app_stream(10);
        firefox.binary = Some("firefox".into());
        state.streams.insert(10, firefox);

        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[
                ("alsa_output.usb", 0.7, false),
                ("bluez_output.headset", 0.5, false),
            ],
            &[
                ("bin:firefox", 0.4, false, None),
                ("app:com.spotify.Client", 0.6, false, None),
            ],
            Some("bluez_output.headset"),
        ));

        update(&mut state, Message::ApplyProfile("Work".into()));

        assert!((state.streams.get(&100).unwrap().average_volume() - 0.7).abs() < 1e-6);
        assert!((state.streams.get(&10).unwrap().average_volume() - 0.4).abs() < 1e-6);

        assert!(state.pending.sinks.contains_key("bluez_output.headset"));
        assert!(state.pending.apps.contains_key("app:com.spotify.Client"));
        assert_eq!(
            state.pending.default_sink.as_deref(),
            Some("bluez_output.headset"),
        );
    }

    #[test]
    fn pending_sink_applies_when_matching_sink_connects() {
        let mut state = boot_state();
        state.pending.sinks.insert(
            "bluez_output.headset".into(),
            DeviceSettings {
                volume: 0.5,
                muted: true,
            },
        );

        let new_sink = sink_stream(200, "bluez_output.headset");
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(new_sink))),
        );

        let live = state.streams.get(&200).unwrap();
        assert!((live.average_volume() - 0.5).abs() < 1e-6);
        assert!(live.muted);
        assert!(state.pending.sinks.is_empty());
    }

    #[test]
    fn pending_app_applies_when_matching_app_connects() {
        let mut state = boot_state();
        state.pending.apps.insert(
            "bin:firefox".into(),
            AppSettings {
                volume: 0.25,
                muted: false,
                target_sink_name: Some("alsa_output.usb".into()),
            },
        );

        let mut firefox = app_stream(11);
        firefox.binary = Some("firefox".into());
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(firefox))),
        );

        let live = state.streams.get(&11).unwrap();
        assert!((live.average_volume() - 0.25).abs() < 1e-6);
        assert_eq!(live.target_sink_name.as_deref(), Some("alsa_output.usb"));
        assert!(state.pending.apps.is_empty());
    }

    #[test]
    fn pending_default_sink_clears_when_matching_sink_connects() {
        let mut state = boot_state();
        state.pending.default_sink = Some("bluez_output.headset".into());

        let s = sink_stream(200, "bluez_output.headset");
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(s))),
        );

        assert!(state.pending.default_sink.is_none());
    }

    #[test]
    fn delete_last_profile_wipes_pending_and_reseeds_default() {
        let mut state = boot_state();
        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[("alsa_output.usb", 0.7, false)],
            &[],
            None,
        ));
        state.profiles.active = Some("Work".into());
        state.pending.sinks.insert(
            "bluez_output.headset".into(),
            DeviceSettings {
                volume: 0.5,
                muted: false,
            },
        );

        update(&mut state, Message::DeleteProfile("Work".into()));

        assert!(state.profiles.find("Work").is_none());
        // Deleting the last profile re-seeds an active `Default`.
        assert_eq!(state.profiles.profiles.len(), 1);
        assert_eq!(state.profiles.active.as_deref(), Some("Default"));
        assert!(state.pending.is_empty());
    }

    #[test]
    fn delete_active_profile_repoints_active_to_remaining() {
        let mut state = boot_state();
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));
        state
            .profiles
            .insert_or_replace(profile_with("Gaming", &[], &[], None));
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::DeleteProfile("Work".into()));

        assert!(state.profiles.find("Work").is_none());
        // Active re-points to the first remaining profile, never None.
        assert_eq!(state.profiles.active.as_deref(), Some("Gaming"));
    }

    #[test]
    fn delete_inactive_profile_preserves_pending_and_active_marker() {
        let mut state = boot_state();
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));
        state
            .profiles
            .insert_or_replace(profile_with("Gaming", &[], &[], None));
        state.profiles.active = Some("Work".into());
        state.pending.sinks.insert(
            "x".into(),
            DeviceSettings {
                volume: 0.5,
                muted: false,
            },
        );

        update(&mut state, Message::DeleteProfile("Gaming".into()));

        assert!(state.profiles.find("Work").is_some());
        assert!(state.profiles.find("Gaming").is_none());
        assert_eq!(state.profiles.active.as_deref(), Some("Work"));
        assert!(
            !state.pending.is_empty(),
            "untouched delete shouldn't wipe pending"
        );
    }

    #[test]
    fn create_modal_confirm_snapshots_current_state_and_marks_active() {
        let mut state = boot_state();
        let mut sink = sink_stream(100, "alsa_output.usb");
        sink.channel_volumes = vec![0.8, 0.8];
        sink.is_default = true;
        state.streams.insert(100, sink);
        let mut app = app_stream(10);
        app.binary = Some("firefox".into());
        app.channel_volumes = vec![0.3, 0.3];
        state.streams.insert(10, app);

        update(&mut state, Message::OpenCreateProfileModal);
        update(&mut state, Message::ModalNameChanged("Work".into()));
        update(&mut state, Message::ModalConfirm);

        let saved = state.profiles.find("Work").expect("saved profile");
        assert_eq!(saved.default_sink.as_deref(), Some("alsa_output.usb"));
        assert!((saved.sinks["alsa_output.usb"].volume - 0.8).abs() < 1e-6);
        assert!((saved.apps["bin:firefox"].volume - 0.3).abs() < 1e-6);

        assert_eq!(state.profiles.active.as_deref(), Some("Work"));
        assert!(state.modal.is_none());
    }

    #[test]
    fn create_modal_confirm_with_blank_name_keeps_modal_open_with_error() {
        let mut state = boot_state();
        update(&mut state, Message::OpenCreateProfileModal);
        update(&mut state, Message::ModalNameChanged("   ".into()));
        update(&mut state, Message::ModalConfirm);

        match state.modal {
            Some(Modal::CreateProfile { ref error, .. }) => {
                assert!(error.is_some(), "blank submit should surface an error");
            }
            other => panic!("expected create modal still open, got {other:?}"),
        }
    }

    #[test]
    fn rename_modal_renames_in_place_and_updates_active_marker() {
        let mut state = boot_state();
        for name in ["Work", "Gaming", "Quiet"] {
            state
                .profiles
                .insert_or_replace(profile_with(name, &[], &[], None));
        }
        state.profiles.active = Some("Gaming".into());

        update(&mut state, Message::OpenRenameProfileModal("Gaming".into()));
        update(&mut state, Message::ModalNameChanged("Play".into()));
        update(&mut state, Message::ModalConfirm);

        assert!(state.profiles.find("Gaming").is_none());
        assert!(state.profiles.find("Play").is_some());
        assert_eq!(state.profiles.active.as_deref(), Some("Play"));
        assert!(state.modal.is_none());
        let names: Vec<&str> = state
            .profiles
            .profiles
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["Work", "Play", "Quiet"]);
    }

    #[test]
    fn rename_modal_rejects_collision_with_existing_profile() {
        let mut state = boot_state();
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));
        state
            .profiles
            .insert_or_replace(profile_with("Gaming", &[], &[], None));

        update(&mut state, Message::OpenRenameProfileModal("Work".into()));
        update(&mut state, Message::ModalNameChanged("Gaming".into()));
        update(&mut state, Message::ModalConfirm);

        assert!(state.profiles.find("Work").is_some());
        match state.modal {
            Some(Modal::RenameProfile { ref error, .. }) => {
                assert!(error.is_some());
            }
            other => panic!("expected rename modal still open, got {other:?}"),
        }
    }

    #[test]
    fn delete_modal_confirm_removes_profile() {
        let mut state = boot_state();
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::OpenDeleteProfileModal("Work".into()));
        assert!(matches!(state.modal, Some(Modal::DeleteProfile { .. })));
        update(&mut state, Message::ModalConfirm);

        assert!(state.profiles.find("Work").is_none());
        // Deleting the last profile re-seeds the default.
        assert_eq!(state.profiles.active.as_deref(), Some("Default"));
        assert!(state.modal.is_none());
    }

    #[test]
    fn modal_dismiss_closes_without_acting() {
        let mut state = boot_state();
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));

        update(&mut state, Message::OpenDeleteProfileModal("Work".into()));
        update(&mut state, Message::ModalDismiss);

        assert!(state.profiles.find("Work").is_some());
        assert!(state.modal.is_none());
    }

    #[test]
    fn apply_profile_overrides_inherited_tombstone_state() {
        let mut state = boot_state();
        let mut firefox = app_stream(10);
        firefox.binary = Some("firefox".into());
        firefox.channel_volumes = vec![0.9, 0.9];
        state.streams.insert(10, firefox);
        state.tombstoned.insert(10);

        state.profiles.insert_or_replace(profile_with(
            "Quiet",
            &[],
            &[("bin:firefox", 0.1, false, None)],
            None,
        ));

        update(&mut state, Message::ApplyProfile("Quiet".into()));

        let row = state.streams.get(&10).unwrap();
        assert!((row.average_volume() - 0.1).abs() < 1e-6);
        assert!(state.tombstoned.contains(&10));
    }

    #[test]
    fn slider_change_dirties_when_a_profile_is_active() {
        let mut state = boot_state();
        state.streams.insert(10, app_stream(10));
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::VolumeChanged(10, 1.0));
        assert!(state.dirty);
    }

    #[test]
    fn slider_change_without_active_profile_does_not_dirty() {
        let mut state = boot_state();
        state.streams.insert(10, app_stream(10));

        update(&mut state, Message::VolumeChanged(10, 1.0));
        assert!(!state.dirty);
    }

    #[test]
    fn autosave_tick_writes_current_state_into_active_profile() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut app = app_stream(10);
        app.binary = Some("firefox".into());
        state.streams.insert(10, app);
        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[("alsa_output.usb", 0.2, false)],
            &[("bin:firefox", 0.2, false, None)],
            None,
        ));
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::VolumeChanged(100, 1.0));
        update(&mut state, Message::VolumeChanged(10, 1.0));
        assert!(state.dirty);

        update(&mut state, Message::AutoSaveTick);
        assert!(!state.dirty);

        let saved = state.profiles.find("Work").unwrap();
        assert!((saved.sinks["alsa_output.usb"].volume - 1.0).abs() < 1e-6);
        assert!((saved.apps["bin:firefox"].volume - 1.0).abs() < 1e-6);
    }

    /// A headset in a drawer and an app that is not running are still part of
    /// the profile, whatever else is moved while they are away.
    #[test]
    fn autosave_keeps_what_is_saved_for_anything_not_connected() {
        let mut state = boot_state();
        let mut speakers = sink_stream(100, "alsa_output.usb");
        speakers.is_default = true;
        state.streams.insert(100, speakers);
        let mut saved = profile_with(
            "Work",
            &[
                ("alsa_output.usb", 0.2, false),
                ("bluez_output.headset", 0.5, true),
            ],
            &[(
                "app:com.spotify.Client",
                0.6,
                false,
                Some("alsa_output.usb"),
            )],
            Some("bluez_output.headset"),
        );
        saved.sources.insert(
            "alsa_input.mic".into(),
            DeviceSettings {
                volume: 0.3,
                muted: false,
            },
        );
        saved.default_source = Some("alsa_input.mic".into());
        state.profiles.insert_or_replace(saved.clone());
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::VolumeChanged(100, 1.0));
        update(&mut state, Message::AutoSaveTick);

        let mut want = saved;
        want.sinks.insert(
            "alsa_output.usb".into(),
            DeviceSettings {
                volume: 1.0,
                muted: false,
            },
        );
        assert_eq!(state.profiles.find("Work"), Some(&want));
    }

    /// Picking another default while the saved one is away is a decision, and
    /// the saved one coming back does not undo it.
    #[test]
    fn a_default_picked_by_hand_replaces_an_absent_one() {
        let mut state = boot_state();
        let mut speakers = sink_stream(100, "alsa_output.usb");
        speakers.is_default = true;
        state.streams.insert(100, speakers);
        state
            .streams
            .insert(101, sink_stream(101, "alsa_output.hdmi"));
        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[],
            &[],
            Some("bluez_output.headset"),
        ));
        update(&mut state, Message::ApplyProfile("Work".into()));

        update(&mut state, Message::MakeDefault(101));
        for (id, is_default) in [(100, false), (101, true)] {
            let mut echo = state.streams[&id].clone();
            echo.is_default = is_default;
            update(
                &mut state,
                Message::Worker(Box::new(WorkerEvent::StreamUpdated(echo))),
            );
        }
        update(&mut state, Message::AutoSaveTick);
        assert_eq!(
            state.profiles.find("Work").unwrap().default_sink.as_deref(),
            Some("alsa_output.hdmi")
        );

        let commands = commands_for(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(sink_stream(
                200,
                "bluez_output.headset",
            )))),
        );
        assert!(
            !commands
                .iter()
                .any(|c| matches!(c, Command::SetDefaultSink { .. })),
            "{commands:?}"
        );
    }

    /// An app is saved by what it is playing. A row waiting for it to come back
    /// and a notification sound say nothing about it.
    #[test]
    fn autosave_takes_an_apps_settings_from_what_it_is_playing() {
        let firefox = |id, volume| {
            let mut s = app_stream(id);
            s.binary = Some("firefox".into());
            s.set_uniform_volume(volume);
            s
        };
        let mut ping = firefox(12, 1.0);
        ping.media_role = Some("Notification".into());

        let mut state = boot_state();
        state.streams.insert(10, firefox(10, 0.8));
        state.streams.insert(11, firefox(11, 0.1));
        state.tombstoned.insert(11);
        state.streams.insert(12, ping.clone());
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], None));
        state.profiles.active = Some("Work".into());
        state.dirty = true;
        update(&mut state, Message::AutoSaveTick);
        let saved = |state: &App| state.profiles.find("Work").unwrap().apps["bin:firefox"].clone();
        assert!((saved(&state).volume - 0.8).abs() < 1e-6, "the live one");

        // With nothing playing, the idle row is where the user's edits are.
        state.streams.remove(&10);
        state.dirty = true;
        update(&mut state, Message::AutoSaveTick);
        assert!((saved(&state).volume - 0.1).abs() < 1e-6, "the idle row");

        // With only the sound left, what is saved stands.
        state.streams.remove(&11);
        state.tombstoned.clear();
        state.dirty = true;
        update(&mut state, Message::AutoSaveTick);
        assert!((saved(&state).volume - 0.1).abs() < 1e-6, "still that");
    }

    /// With the saved default away, the device standing in for it looks like
    /// the default already. A click on it still has to count.
    #[test]
    fn the_device_standing_in_for_an_absent_default_can_be_picked() {
        let mut state = boot_state();
        let mut speakers = sink_stream(100, "alsa_output.usb");
        speakers.is_default = true;
        state.streams.insert(100, speakers);
        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[],
            &[],
            Some("bluez_output.headset"),
        ));
        update(&mut state, Message::ApplyProfile("Work".into()));

        update(&mut state, Message::MakeDefault(100));
        update(&mut state, Message::AutoSaveTick);
        assert_eq!(
            state.profiles.find("Work").unwrap().default_sink.as_deref(),
            Some("alsa_output.usb")
        );
        assert!(state.pending.default_sink.is_none());

        // Once it is the saved one too there is nothing left to do.
        assert!(commands_for(&mut state, Message::MakeDefault(100)).is_empty());
        assert!(!state.dirty);
    }

    /// A pick is the user's until it is saved, so it survives a save that runs
    /// before the audio server has answered, and applying the profile again
    /// takes it back.
    #[test]
    fn a_default_pick_is_saved_with_the_profile_and_not_before() {
        let mut state = boot_state();
        let mut speakers = sink_stream(100, "alsa_output.usb");
        speakers.is_default = true;
        state.streams.insert(100, speakers);
        state
            .streams
            .insert(101, sink_stream(101, "alsa_output.hdmi"));
        state
            .profiles
            .insert_or_replace(profile_with("Work", &[], &[], Some("alsa_output.usb")));
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::MakeDefault(101));
        let commands = commands_for(&mut state, Message::ApplyProfile("Work".into()));
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, Command::SetDefaultSink { node_name } if node_name == "alsa_output.usb")),
            "{commands:?}"
        );

        update(&mut state, Message::MakeDefault(101));
        update(&mut state, Message::AutoSaveTick);
        assert_eq!(
            state.profiles.find("Work").unwrap().default_sink.as_deref(),
            Some("alsa_output.hdmi")
        );
    }

    #[test]
    fn autosave_tick_is_noop_without_active_profile() {
        let mut state = boot_state();
        state.streams.insert(10, app_stream(10));

        update(&mut state, Message::AutoSaveTick);
        assert!(state.profiles.profiles.is_empty());
        assert!(!state.dirty);
    }

    #[test]
    fn geometry_changed_with_new_values_dirties_state() {
        let mut state = boot_state();
        assert!(!state.file_stale);

        update(
            &mut state,
            Message::GeometryChanged {
                width: 900,
                height: 800,
                maximized: false,
                fitted: false,
            },
        );

        assert_eq!(state.geometry.width, 900);
        assert_eq!(state.geometry.height, 800);
        assert!(!state.geometry.maximized);
        assert!(state.file_stale);
    }

    #[test]
    fn geometry_changed_with_same_values_does_not_dirty() {
        let mut state = boot_state();
        let original = state.geometry;

        update(
            &mut state,
            Message::GeometryChanged {
                width: original.width,
                height: original.height,
                maximized: original.maximized,
                fitted: original.fitted,
            },
        );

        assert!(!state.file_stale);
    }

    #[test]
    fn autosave_tick_clears_file_stale_even_without_path() {
        // No store_path: persistence is off but the dirty flag must still
        // clear so the tick doesn't retry forever.
        let mut state = boot_state();
        update(
            &mut state,
            Message::GeometryChanged {
                width: 900,
                height: 800,
                maximized: true,
                fitted: false,
            },
        );
        assert!(state.file_stale);

        update(&mut state, Message::AutoSaveTick);
        assert!(!state.file_stale);
    }

    /// A full disk or a folder that cannot be written passes. What was changed
    /// meanwhile is still there to save once it has.
    #[test]
    fn a_change_that_could_not_be_saved_is_saved_later() {
        let dir = std::env::temp_dir().join(format!(
            "bnksound_state_retry_{}_{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        // A file where the config folder should be, so nothing can go in it.
        let folder = dir.join("bnksound");
        std::fs::write(&folder, "").expect("write");
        let path = folder.join("state.bin");

        let mut state = boot_from(Some(path.clone()));
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        update(&mut state, Message::VolumeChanged(100, 0.5));
        let soon = state.save_due_in().expect("an edit is due a save");
        update(&mut state, Message::AutoSaveTick);
        let later = state.save_due_in().expect("the edit is still due a save");
        assert!(later > soon, "a save that keeps failing has to slow down");

        // The same goes for what is saved on the spot.
        update(&mut state, Message::OpenCreateProfileModal);
        update(&mut state, Message::ModalNameChanged("Work".into()));
        update(&mut state, Message::ModalConfirm);

        std::fs::remove_file(&folder).expect("clear the way");
        update(&mut state, Message::AutoSaveTick);
        assert_eq!(state.save_due_in(), None, "the disk has everything");
        assert_eq!(state.save_error, None);
        let saved = store::load_from(&path).expect("load").profiles;
        assert_eq!(saved, state.profiles);
        assert!(saved.find("Work").is_some());
        assert!(
            saved
                .profiles
                .iter()
                .any(|p| p.sinks.contains_key("alsa_output.usb")),
            "the volume went with it"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autosave_tick_persists_geometry_to_disk_when_dirty() {
        let dir = std::env::temp_dir().join(format!(
            "bnksound_state_geom_{}_{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.bin");

        let mut state = boot_state();
        state.store_path = Some(path.clone());
        update(
            &mut state,
            Message::GeometryChanged {
                width: 1024,
                height: 768,
                maximized: true,
                fitted: true,
            },
        );
        update(&mut state, Message::AutoSaveTick);

        let loaded = store::load_from(&path).expect("load");
        assert_eq!(loaded.window.width, 1024);
        assert_eq!(loaded.window.height, 768);
        assert!(loaded.window.maximized);
        assert!(!state.file_stale);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_profile_flushes_dirty_changes_to_previous_active() {
        let mut state = boot_state();
        let mut app = app_stream(10);
        app.binary = Some("firefox".into());
        state.streams.insert(10, app);

        state.profiles.insert_or_replace(profile_with(
            "A",
            &[],
            &[("bin:firefox", 0.2, false, None)],
            None,
        ));
        state.profiles.insert_or_replace(profile_with(
            "B",
            &[],
            &[("bin:firefox", 0.9, false, None)],
            None,
        ));
        state.profiles.active = Some("A".into());

        update(&mut state, Message::VolumeChanged(10, 1.0));
        assert!(state.dirty);

        update(&mut state, Message::ApplyProfile("B".into()));

        let saved_a = state.profiles.find("A").unwrap();
        assert!((saved_a.apps["bin:firefox"].volume - 1.0).abs() < 1e-6);
        assert!((state.streams.get(&10).unwrap().average_volume() - 0.9).abs() < 1e-6);
        assert!(!state.dirty);
        assert_eq!(state.profiles.active.as_deref(), Some("B"));
    }

    #[test]
    fn reapplying_active_profile_does_not_flush_dirty() {
        let mut state = boot_state();
        let mut app = app_stream(10);
        app.binary = Some("firefox".into());
        state.streams.insert(10, app);

        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[],
            &[("bin:firefox", 0.2, false, None)],
            None,
        ));
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::VolumeChanged(10, 1.0));
        assert!(state.dirty);

        update(&mut state, Message::ApplyProfile("Work".into()));

        assert!((state.streams.get(&10).unwrap().average_volume() - 0.2).abs() < 1e-6);
        let saved = state.profiles.find("Work").unwrap();
        assert!((saved.apps["bin:firefox"].volume - 0.2).abs() < 1e-6);
        assert!(!state.dirty);
    }

    #[test]
    fn toggle_palette_opens_and_closes_with_reset() {
        let mut state = boot_state();

        update(&mut state, Message::TogglePalette);
        assert!(palette(&state).query.is_empty());
        assert_eq!(palette(&state).selected, 0);

        // Type into it and close: the state goes with the panel.
        state.palette = Some(CommandPalette {
            query: "typed".into(),
            selected: 3,
            ..CommandPalette::default()
        });
        update(&mut state, Message::TogglePalette);
        assert!(state.palette.is_none());

        // Reopening starts clean rather than restoring what was typed.
        update(&mut state, Message::TogglePalette);
        assert!(palette(&state).query.is_empty());
        assert_eq!(palette(&state).selected, 0);
    }

    #[test]
    fn palette_query_change_resets_selection() {
        let mut state = boot_state();
        state.palette = Some(CommandPalette {
            selected: 4,
            ..CommandPalette::default()
        });

        update(&mut state, Message::PaletteQueryChanged("mute".into()));
        assert_eq!(palette(&state).query, "mute");
        assert_eq!(palette(&state).selected, 0);
    }

    #[test]
    fn app_row_key_groups_by_identity_and_falls_back_to_node_id() {
        let mut helium_a = app_stream(113);
        helium_a.binary = Some("helium".into());
        let mut helium_b = app_stream(124);
        helium_b.binary = Some("helium".into());

        assert_eq!(app_row_key(&helium_a), app_row_key(&helium_b));

        let bare = app_stream(7);
        assert_eq!(app_row_key(&bare), "node:7");
    }

    fn helium_pair_state() -> (App, String) {
        let mut state = boot_state();
        let mut a = app_stream(113);
        a.binary = Some("helium".into());
        a.channel_volumes = vec![0.3, 0.3];
        let mut b = app_stream(124);
        b.binary = Some("helium".into());
        b.channel_volumes = vec![1.0, 1.0];
        state.streams.insert(a.id, a);
        state.streams.insert(b.id, b);
        let key = "bin:helium".to_string();
        (state, key)
    }

    #[test]
    fn group_volume_proportional_scaling_preserves_ratio() {
        let (mut state, key) = helium_pair_state();
        // Old master cubic = max(cbrt(0.3), cbrt(1.0)) = 1.0; ratio 0.5.
        let target_cubic = 0.5_f32;
        update(
            &mut state,
            Message::GroupVolumeChanged {
                key: key.clone(),
                cubic: target_cubic,
            },
        );

        let a_linear = state.streams[&113].average_volume();
        let b_linear = state.streams[&124].average_volume();
        // B (the master) lands at target_cubic; A keeps the cubic ratio.
        let b_cubic = linear_to_cubic(b_linear);
        assert!((b_cubic - target_cubic).abs() < 1e-4, "b_cubic={b_cubic}");
        let a_cubic = linear_to_cubic(a_linear);
        let expected_a_cubic = linear_to_cubic(0.3) * 0.5;
        assert!(
            (a_cubic - expected_a_cubic).abs() < 1e-4,
            "a_cubic={a_cubic}, expected≈{expected_a_cubic}",
        );
    }

    #[test]
    fn group_volume_uniform_when_all_members_silent() {
        let mut state = boot_state();
        let mut a = app_stream(113);
        a.binary = Some("helium".into());
        a.channel_volumes = vec![0.0, 0.0];
        let mut b = app_stream(124);
        b.binary = Some("helium".into());
        b.channel_volumes = vec![0.0, 0.0];
        state.streams.insert(a.id, a);
        state.streams.insert(b.id, b);

        update(
            &mut state,
            Message::GroupVolumeChanged {
                key: "bin:helium".into(),
                cubic: 0.5,
            },
        );

        let expected = cubic_to_linear(0.5);
        for id in [113, 124] {
            assert!((state.streams[&id].average_volume() - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn group_volume_clamps_each_member_to_max_volume() {
        let mut state = boot_state();
        let mut a = app_stream(113);
        a.binary = Some("helium".into());
        a.channel_volumes = vec![0.5, 0.5];
        let mut b = app_stream(124);
        b.binary = Some("helium".into());
        b.channel_volumes = vec![1.0, 1.0];
        state.streams.insert(a.id, a);
        state.streams.insert(b.id, b);

        // Master cubic ~= 1.0 → ratio 1.5; member B would land at 1.5
        // cubic but stays at MAX_VOLUME, while A scales freely.
        update(
            &mut state,
            Message::GroupVolumeChanged {
                key: "bin:helium".into(),
                cubic: MAX_VOLUME,
            },
        );

        let b_cubic = linear_to_cubic(state.streams[&124].average_volume());
        assert!((b_cubic - MAX_VOLUME).abs() < 1e-4);
    }

    #[test]
    fn group_mute_mutes_all_when_any_unmuted() {
        let (mut state, key) = helium_pair_state();
        // a unmuted, b muted → toggling should mute all.
        state.streams.get_mut(&124).unwrap().muted = true;

        update(&mut state, Message::GroupMuteToggled(key));
        assert!(state.streams[&113].muted);
        assert!(state.streams[&124].muted);
    }

    #[test]
    fn group_mute_unmutes_all_when_already_all_muted() {
        let (mut state, key) = helium_pair_state();
        state.streams.get_mut(&113).unwrap().muted = true;
        state.streams.get_mut(&124).unwrap().muted = true;

        update(&mut state, Message::GroupMuteToggled(key));
        assert!(!state.streams[&113].muted);
        assert!(!state.streams[&124].muted);
    }

    #[test]
    fn group_set_target_pins_every_member() {
        let (mut state, key) = helium_pair_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));

        update(
            &mut state,
            Message::GroupSetStreamTarget { key, sink_id: 100 },
        );
        assert_eq!(
            state.streams[&113].target_sink_name.as_deref(),
            Some("alsa_output.usb")
        );
        assert_eq!(
            state.streams[&124].target_sink_name.as_deref(),
            Some("alsa_output.usb")
        );
    }

    #[test]
    fn group_clear_target_unpins_every_member() {
        let (mut state, key) = helium_pair_state();
        state.streams.get_mut(&113).unwrap().target_sink_name = Some("alsa_output.usb".into());
        state.streams.get_mut(&124).unwrap().target_sink_name = Some("alsa_output.usb".into());

        update(&mut state, Message::GroupClearStreamTarget(key));
        assert_eq!(state.streams[&113].target_sink_name, None);
        assert_eq!(state.streams[&124].target_sink_name, None);
    }

    #[test]
    fn group_toggle_expanded_flips_membership_for_multi_member_groups() {
        let (mut state, key) = helium_pair_state();
        assert!(state.expanded_groups.is_empty());

        update(&mut state, Message::GroupToggleExpanded(key.clone()));
        assert!(state.expanded_groups.contains(&key));

        update(&mut state, Message::GroupToggleExpanded(key.clone()));
        assert!(!state.expanded_groups.contains(&key));
    }

    #[test]
    fn group_toggle_expanded_noops_for_single_member_groups() {
        let mut state = boot_state();
        let mut spotify = app_stream(50);
        spotify.binary = Some("spotify".into());
        state.streams.insert(50, spotify);

        update(
            &mut state,
            Message::GroupToggleExpanded("bin:spotify".into()),
        );
        assert!(
            state.expanded_groups.is_empty(),
            "single-member group should not expand"
        );
    }

    #[test]
    fn group_toggle_expanded_drops_key_when_group_shrinks_to_one() {
        // Two-tab Helium expanded; if one tab disappears the toggle
        // path normalises away the now-pointless expansion the next
        // time the user tries to interact with it.
        let (mut state, key) = helium_pair_state();
        state.expanded_groups.insert(key.clone());
        state.streams.remove(&124);

        update(&mut state, Message::GroupToggleExpanded(key.clone()));
        assert!(!state.expanded_groups.contains(&key));
    }

    #[test]
    fn members_of_app_row_filters_to_matching_app_streams_only() {
        let (mut state, key) = helium_pair_state();
        // Spotify and a sink should not appear among Helium members.
        let mut spotify = app_stream(99);
        spotify.binary = Some("spotify".into());
        state.streams.insert(99, spotify);
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));

        let mut members = members_of_app_row(&state, &key);
        members.sort();
        assert_eq!(members, vec![113, 124]);
    }

    #[test]
    fn palette_select_next_and_prev_wrap_within_filtered_count() {
        let mut state = boot_state();
        state.palette = Some(CommandPalette::default());
        // No streams, no profiles → only "profile: create" matches, so
        // the visible window has exactly one row.
        update(&mut state, Message::PaletteSelectNext);
        assert_eq!(palette(&state).selected, 0, "single-row list stays put");
        update(&mut state, Message::PaletteSelectPrev);
        assert_eq!(palette(&state).selected, 0);

        // Two profiles add enough commands for navigation to move.
        state.profiles.insert_or_replace(Profile {
            name: "A".into(),
            ..Profile::default()
        });
        state.profiles.insert_or_replace(Profile {
            name: "B".into(),
            ..Profile::default()
        });

        update(&mut state, Message::PaletteSelectNext);
        assert_eq!(palette(&state).selected, 1);
        update(&mut state, Message::PaletteSelectPrev);
        assert_eq!(palette(&state).selected, 0);
        // Wrap-around from the top.
        update(&mut state, Message::PaletteSelectPrev);
        let cmd_count = command_palette::build_commands(&state).len();
        assert_eq!(palette(&state).selected, cmd_count - 1);
    }

    /// A palette with more commands than the list can show at once.
    fn long_palette_state() -> App {
        let mut state = boot_state();
        state.palette = Some(CommandPalette::default());
        for i in 0..command_palette::VISIBLE_ROWS + 4 {
            state.profiles.insert_or_replace(Profile {
                name: format!("profile {i}"),
                ..Profile::default()
            });
        }
        assert!(
            command_palette::build_commands(&state).len() > command_palette::VISIBLE_ROWS,
            "scene needs a list longer than the window"
        );
        state
    }

    #[test]
    fn walking_down_scrolls_only_once_the_selection_reaches_the_bottom() {
        let mut state = long_palette_state();
        for _ in 0..command_palette::VISIBLE_ROWS - 1 {
            update(&mut state, Message::PaletteSelectNext);
        }
        assert_eq!(palette(&state).selected, command_palette::VISIBLE_ROWS - 1);
        assert_eq!(
            palette(&state).scroll,
            0,
            "the last visible row needs no scroll"
        );

        update(&mut state, Message::PaletteSelectNext);
        assert_eq!(
            palette(&state).scroll,
            1,
            "one row past the window moves it one"
        );
    }

    #[test]
    fn wrapping_past_either_end_shows_the_row_it_lands_on() {
        let mut state = long_palette_state();
        let count = command_palette::build_commands(&state)
            .len()
            .min(command_palette::MAX_VISIBLE);

        // Up from the first row wraps to the last, which is off the bottom.
        update(&mut state, Message::PaletteSelectPrev);
        assert_eq!(palette(&state).selected, count - 1);
        assert_eq!(
            palette(&state).scroll,
            count - command_palette::VISIBLE_ROWS,
            "the window ends on the last row"
        );

        // Down from the last row wraps to the first, back at the top.
        update(&mut state, Message::PaletteSelectNext);
        assert_eq!(palette(&state).selected, 0);
        assert_eq!(palette(&state).scroll, 0);
    }

    #[test]
    fn a_new_query_puts_the_list_back_at_the_top() {
        let mut state = long_palette_state();
        update(&mut state, Message::PaletteSelectPrev);
        assert!(palette(&state).scroll > 0);

        update(&mut state, Message::PaletteQueryChanged("profile".into()));
        assert_eq!(palette(&state).scroll, 0);
        assert_eq!(palette(&state).selected, 0);
    }

    #[test]
    fn scrolling_the_list_leaves_the_selection_where_it_was() {
        let mut state = long_palette_state();
        update(&mut state, Message::PaletteScrollTo(3));
        assert_eq!(palette(&state).scroll, 3);
        assert_eq!(palette(&state).selected, 0, "the wheel selects nothing");
    }

    /// The open palette. Every caller has just opened one.
    fn palette(state: &App) -> &CommandPalette {
        state.palette.as_ref().expect("the palette is open")
    }

    fn source_stream(id: u32, node_name: &str) -> AudioStream {
        let mut s = sink_stream(id, node_name);
        s.kind = StreamKind::Source;
        s
    }

    #[test]
    fn apply_profile_applies_live_sources_and_stages_unmatched() {
        let mut state = boot_state();
        // Live capture device matching one profile source entry.
        state
            .streams
            .insert(300, source_stream(300, "alsa_input.usb"));

        let mut profile = Profile {
            name: "Call".into(),
            // Default points at a source that isn't connected yet, so it
            // must be staged rather than applied.
            default_source: Some("bluez_input.headset".into()),
            ..Profile::default()
        };
        profile.sources.insert(
            "alsa_input.usb".into(),
            DeviceSettings {
                volume: 0.6,
                muted: true,
            },
        );
        profile.sources.insert(
            "bluez_input.headset".into(),
            DeviceSettings {
                volume: 0.4,
                muted: false,
            },
        );
        state.profiles.insert_or_replace(profile);

        update(&mut state, Message::ApplyProfile("Call".into()));

        // Live source took the saved volume + mute locally.
        let mic = state.streams.get(&300).unwrap();
        assert!((mic.average_volume() - 0.6).abs() < 1e-6);
        assert!(mic.muted);

        // Absent source + default both staged for when the device shows up.
        assert!(state.pending.sources.contains_key("bluez_input.headset"));
        assert_eq!(
            state.pending.default_source.as_deref(),
            Some("bluez_input.headset"),
        );
    }

    #[test]
    fn pending_source_applies_when_matching_source_connects() {
        let mut state = boot_state();
        state.pending.sources.insert(
            "bluez_input.headset".into(),
            DeviceSettings {
                volume: 0.5,
                muted: true,
            },
        );

        let new_source = source_stream(400, "bluez_input.headset");
        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(new_source))),
        );

        let live = state.streams.get(&400).unwrap();
        assert!((live.average_volume() - 0.5).abs() < 1e-6);
        assert!(live.muted);
        assert!(state.pending.sources.is_empty());
    }

    #[test]
    fn stream_removed_for_source_drops_immediately() {
        let mut state = boot_state();
        state
            .streams
            .insert(300, source_stream(300, "alsa_input.usb"));

        update(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamRemoved(300))),
        );

        // Capture devices vanish on unplug just like sinks, no ghost row.
        assert!(!state.streams.contains_key(&300));
        assert!(!state.tombstoned.contains(&300));
    }

    #[test]
    fn toggle_section_flips_only_that_section() {
        let mut state = boot_state();
        // An active profile so the toggle has somewhere to persist.
        state.profiles.insert_or_replace(Profile {
            name: "Work".into(),
            ..Profile::default()
        });
        state.profiles.active = Some("Work".into());
        assert!(state.shows_section(Section::Inputs));

        update(&mut state, Message::ToggleSection(Section::Inputs));
        assert!(!state.shows_section(Section::Inputs));
        // The toggle dirties the active profile so the autosave tick
        // folds the new layout into it.
        assert!(state.dirty);
        // Other sections are untouched.
        assert!(state.shows_section(Section::Outputs));
        assert!(state.shows_section(Section::Apps));

        // Toggling again restores it.
        update(&mut state, Message::ToggleSection(Section::Inputs));
        assert!(state.shows_section(Section::Inputs));
    }

    #[test]
    fn toggled_filter_persists_into_active_profile_on_autosave() {
        let mut state = boot_state();
        state.profiles.insert_or_replace(Profile {
            name: "Work".into(),
            ..Profile::default()
        });
        state.profiles.active = Some("Work".into());

        update(&mut state, Message::ToggleSection(Section::Apps));
        update(&mut state, Message::AutoSaveTick);

        let saved = state.profiles.find("Work").unwrap();
        assert!(!saved.section_filter.apps);
        assert!(saved.section_filter.outputs);
        assert!(saved.section_filter.inputs);
    }

    #[test]
    fn mute_all_mutes_every_output_then_unmutes() {
        let mut state = boot_state();
        state.streams.insert(1, sink_stream(1, "alsa_output.a"));
        state.streams.insert(2, sink_stream(2, "alsa_output.b"));
        // A source is left untouched by the output-only mute-all.
        state.streams.insert(3, source_stream(3, "alsa_input.mic"));
        assert!(!state.all_outputs_muted());

        update(&mut state, Message::MuteAllToggled);
        assert!(state.streams[&1].muted);
        assert!(state.streams[&2].muted);
        assert!(!state.streams[&3].muted);
        assert!(state.all_outputs_muted());

        update(&mut state, Message::MuteAllToggled);
        assert!(!state.streams[&1].muted);
        assert!(!state.streams[&2].muted);
        assert!(!state.all_outputs_muted());
    }

    /// A state file that will not decode is the only copy of whatever the user
    /// had. Booting from defaults and then saving would write straight over it,
    /// so it has to be set aside before that first save can happen.
    #[test]
    fn a_state_file_that_will_not_load_is_kept_rather_than_overwritten() {
        let dir = std::env::temp_dir().join(format!(
            "bnksound_state_bad_{}_{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("state.bin");
        // A version this build does not read, which is what a downgrade sees.
        let mut bytes = b"BNKZ".to_vec();
        bytes.push(99);
        std::fs::write(&path, &bytes).expect("write");

        let mut state = boot_from(Some(path.clone()));
        assert!(
            state
                .load_error
                .as_deref()
                .is_some_and(|s| s.contains("state.bin.bad")),
            "the user is told where it went: {:?}",
            state.load_error,
        );
        let kept = dir.join("state.bin.bad");
        assert_eq!(std::fs::read(&kept).expect("kept file"), bytes);
        assert!(!path.exists(), "the unreadable file is out of the way");

        // The session carries on and saves normally from here.
        state.profiles.active = Some("Default".into());
        state.dirty = true;
        update(&mut state, Message::AutoSaveTick);
        assert!(path.exists(), "a fresh state file takes its place");
        assert_eq!(
            std::fs::read(&kept).expect("kept file"),
            bytes,
            "and the old one is untouched",
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bluetooth AVRCP sinks zero their device volume when muted and do not put
    /// it back on unmute, so every unmute re-asserts the volume behind it.
    #[test]
    fn unmuting_re_asserts_the_volume_and_muting_does_not() {
        let mut state = boot_state();
        let mut s = app_stream(10);
        s.channel_volumes = vec![0.4, 0.4];
        state.streams.insert(10, s);

        let cmds = commands_for(&mut state, Message::MuteToggled(10));
        assert_eq!(
            cmds,
            vec![Command::SetMute {
                node_id: 10,
                mute: true
            }],
            "muting says only that",
        );

        match commands_for(&mut state, Message::MuteToggled(10)).as_slice() {
            [
                Command::SetMute {
                    node_id: 10,
                    mute: false,
                },
                Command::SetVolume {
                    node_id: 10,
                    volume,
                },
            ] => assert!((volume - 0.4).abs() < 1e-6),
            other => panic!("expected an unmute then a volume re-assert, got {other:?}"),
        }
    }

    /// A tombstoned row has no live Node behind it. Its gestures still land in
    /// local state, ready to be replayed, but nothing may go to the server.
    #[test]
    fn a_tombstoned_row_tells_the_server_nothing() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut s = app_stream(10);
        s.binary = Some("firefox".into());
        state.streams.insert(10, s);
        state.tombstoned.insert(10);

        for message in [
            Message::VolumeChanged(10, 1.0),
            Message::MuteToggled(10),
            Message::SetStreamTarget {
                app_id: 10,
                sink_id: 100,
            },
            Message::ClearStreamTarget(10),
        ] {
            let cmds = commands_for(&mut state, message.clone());
            assert!(cmds.is_empty(), "{message:?} should send nothing: {cmds:?}");
        }

        // Every one of them still took locally.
        let row = state.streams.get(&10).expect("row");
        assert!((row.average_volume() - 1.0).abs() < 1e-6);
        assert!(row.muted);
        assert_eq!(row.target_sink_name, None);
    }

    #[test]
    fn a_reconnecting_stream_replays_what_its_ghost_held() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        old.channel_volumes = vec![0.9, 0.9];
        old.muted = true;
        old.target_sink_name = Some("alsa_output.usb".into());
        state.streams.insert(10, old);
        state.tombstoned.insert(10);

        let mut fresh = app_stream(11);
        fresh.binary = Some("firefox".into());
        fresh.channel_volumes = vec![0.2, 0.2];
        let cmds = commands_for(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(fresh))),
        );

        match cmds.as_slice() {
            [
                Command::SetVolume {
                    node_id: 11,
                    volume,
                },
                Command::SetMute {
                    node_id: 11,
                    mute: true,
                },
                Command::SetStreamTarget {
                    node_id: 11,
                    sink_node_name,
                },
            ] => {
                assert!((volume - 0.9).abs() < 1e-6);
                assert_eq!(sink_node_name.as_deref(), Some("alsa_output.usb"));
            }
            other => panic!("expected the ghost's state on the fresh node, got {other:?}"),
        }
    }

    /// Replaying an absent pin would clear the route the stream came back with,
    /// so a reconnect that inherits no pin says nothing about routing.
    #[test]
    fn a_reconnect_with_no_pin_leaves_the_fresh_route_alone() {
        let mut state = boot_state();
        let mut old = app_stream(10);
        old.binary = Some("firefox".into());
        state.streams.insert(10, old.clone());
        state.tombstoned.insert(10);
        old.id = 11;

        let cmds = commands_for(
            &mut state,
            Message::Worker(Box::new(WorkerEvent::StreamAdded(old))),
        );
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, Command::SetStreamTarget { .. })),
            "got {cmds:?}",
        );
    }

    #[test]
    fn applying_a_profile_pushes_every_live_entry_to_the_server() {
        let mut state = boot_state();
        state
            .streams
            .insert(100, sink_stream(100, "alsa_output.usb"));
        let mut firefox = app_stream(10);
        firefox.binary = Some("firefox".into());
        state.streams.insert(10, firefox);
        state.profiles.insert_or_replace(profile_with(
            "Work",
            &[("alsa_output.usb", 0.7, false)],
            &[("bin:firefox", 0.4, true, Some("alsa_output.usb"))],
            Some("alsa_output.usb"),
        ));

        let cmds = commands_for(&mut state, Message::ApplyProfile("Work".into()));

        assert!(
            cmds.iter()
                .any(|c| matches!(c, Command::SetDefaultSink { node_name }
                    if node_name == "alsa_output.usb")),
            "the saved default is named: {cmds:?}",
        );
        assert!(
            cmds.iter().any(|c| matches!(
                c,
                Command::SetMute {
                    node_id: 10,
                    mute: true
                }
            )),
            "the app takes its saved mute: {cmds:?}",
        );
        assert!(
            cmds.iter().any(
                |c| matches!(c, Command::SetStreamTarget { node_id: 10, sink_node_name }
                    if sink_node_name.as_deref() == Some("alsa_output.usb"))
            ),
            "and its saved pin: {cmds:?}",
        );
        // The unmuted sink is set, then re-asserted behind its unmute.
        let sink_volumes = cmds
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    Command::SetVolume {
                        node_id: 100,
                        volume
                    } if (volume - 0.7).abs() < 1e-6
                )
            })
            .count();
        assert_eq!(sink_volumes, 2, "set, then re-asserted on unmute: {cmds:?}");
    }
}
