use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gtk::gdk_pixbuf::Pixbuf;
pub use reko_lib::notification_history::{HistoryEntry, NotificationUrgency as Urgency};
use serde::Serialize;

use crate::body::RichBody;

pub const HISTORY_LIMIT: usize = 100;
pub const MAX_MERGED_SEGMENTS: usize = 50;
/// Completed progress notifications get this fallback lifetime when the client does not
/// provide an explicit timeout (a progress `value` hint alone means "no timeout" in the
/// freedesktop spec, which would otherwise keep a finished operation on screen forever).
pub const PROGRESS_COMPLETE_TIMEOUT: Duration = Duration::from_secs(5);
pub const EXPANDED_LEAVE_DELAY: Duration = Duration::from_secs(5);
/// Short visual hold after a client `CloseNotification` retires a card's last live ID so
/// close-then-notify clients (Discord / Electron) coalesce seamlessly without the island
/// collapsing, dropping Wayland input shape / hover, or twitching between messages.
pub const CLIENT_CLOSE_HOLD: Duration = Duration::from_millis(320);
/// Secondary grace window after a client-closed card actually leaves `active`, in case a slow
/// follow-up `Notify` arrives after `CLIENT_CLOSE_HOLD`.
pub const CLIENT_CLOSE_COALESCE_WINDOW: Duration = Duration::from_millis(750);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Action {
    pub key: String,
    pub label: String,
}

#[derive(Default)]
pub struct Message {
    pub app: String,
    pub summary: String,
    pub body: String,
    pub rich_body: Option<Rc<RichBody>>,
    pub icon: Option<Pixbuf>,
    pub app_icon: String,
    pub desktop_entry: Option<String>,
    pub icon_path: Option<PathBuf>,
    pub actions: Vec<Action>,
    pub timeout: Option<Duration>,
    pub urgency: Urgency,
    pub critical: bool,
    pub resident: bool,
    pub transient: bool,
    /// True when hints indicate a synchronous/progress OSD update (`value`, `synchronous`, etc.)
    /// that should overwrite in place rather than append lines.
    pub synchronous: bool,
    /// Application-reported completion percentage (0–100).
    pub progress: Option<u8>,
}

impl Message {
    fn has_body(&self) -> bool {
        self.rich_body.is_some() || !self.body.trim().is_empty()
    }

    /// A live progress notification: its own persistent bubble, excluded from the normal
    /// auto-hiding stack until the client reports completion or the bar reaches 100%.
    ///
    /// A `value` hint below 100 is the unambiguous case. Indeterminate progress clients
    /// (ReCircles' initial "Scanning…") only send `resident` + `synchronous` hints with no
    /// timeout, which is also treated as live progress. `value = 100` always completes.
    fn is_live_progress(&self) -> bool {
        if self.progress == Some(100) {
            return false;
        }
        self.progress.is_some() || (self.resident && self.synchronous && self.timeout.is_none())
    }

    fn take_body_segment(&mut self, seq: u64) -> Option<BodySegment> {
        self.has_body().then(|| BodySegment {
            seq,
            text: self.body.trim().to_owned(),
            rich: self.rich_body.take(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Stage {
    /// Initial circle pop-in -> horizontal X-scale pill showing icon + header + title.
    #[default]
    Compact,
    /// Full notification box opened on hovering (or clicking) the compact pill.
    Expanded,
}

#[derive(Clone, Debug)]
pub struct BodySegment {
    pub seq: u64,
    pub text: String,
    pub rich: Option<Rc<RichBody>>,
}

pub struct Notice {
    pub id: u32,
    /// All currently-open D-Bus notification IDs represented by this card (oldest -> newest).
    pub live_ids: Vec<u32>,
    pub action_id: u32,
    actions_since: u64,
    pub revision: u64,
    pub received_unix_ms: u64,
    pub message: Message,
    pub body_segments: Vec<BodySegment>,
    /// Set when a client `CloseNotification` retired the last live ID of this card.
    /// The card stays visually intact until this deadline so close-then-notify bursts coalesce
    /// in place with zero close/reopen twitch.
    pub pending_close_at: Option<Instant>,
}

impl Notice {
    fn new(id: u32, revision: u64, mut message: Message) -> Self {
        let body_segments = message.take_body_segment(revision).into_iter().collect();
        Self {
            id,
            live_ids: vec![id],
            action_id: id,
            actions_since: revision,
            revision,
            received_unix_ms: unix_time_ms(),
            message,
            body_segments,
            pending_close_at: None,
        }
    }

    fn matches_id(&self, id: u32) -> bool {
        self.id == id || self.live_ids.contains(&id)
    }

    fn add_live_id(&mut self, id: u32) {
        if !self.live_ids.contains(&id) {
            self.live_ids.push(id);
        }
    }

    /// Replaces this card's content in place with an update that reuses `id`.
    /// Returns the incoming timeout so the caller can retarget stage deadlines.
    fn replace_with(
        &mut self,
        id: u32,
        revision: u64,
        mut message: Message,
        evicted_icons: &mut Vec<PathBuf>,
    ) -> Option<Duration> {
        if let Some(old_icon) = self.message.icon_path.take() {
            if message.icon_path.as_ref() != Some(&old_icon) {
                evicted_icons.push(old_icon);
            }
        }
        let new_timeout = message.timeout;
        if self.message.actions != message.actions
            || self.action_id != id
            || self.pending_close_at.is_some()
        {
            self.actions_since = revision;
        }
        self.pending_close_at = None;
        self.add_live_id(id);
        self.revision = revision;
        self.received_unix_ms = unix_time_ms();
        self.action_id = id;
        self.body_segments = message.take_body_segment(revision).into_iter().collect();
        self.message = message;
        new_timeout
    }

    fn can_coalesce(&self, incoming: &Message) -> bool {
        // Progress notices only replace by ID. They never merge with same-sender chat messages.
        let incoming_summary = incoming.summary.trim();
        self.message.progress.is_none()
            && incoming.progress.is_none()
            && !incoming_summary.is_empty()
            && self.message.summary.trim() == incoming_summary
            && sender_app_key(&self.message).eq_ignore_ascii_case(sender_app_key(incoming))
    }

    fn to_archived(&self) -> ArchivedNotice {
        ArchivedNotice {
            id: self.id,
            revision: self.revision,
            received_unix_ms: self.received_unix_ms,
            app: self.message.app.clone(),
            summary: self.message.summary.clone(),
            body: self.message.body.clone(),
            urgency: self.message.urgency,
            critical: self.message.critical,
            app_icon: self.message.app_icon.clone(),
            desktop_entry: self.message.desktop_entry.clone(),
            icon_path: self.message.icon_path.clone(),
        }
    }
}

fn sender_app_key(message: &Message) -> &str {
    let app = message.app.trim();
    if !app.is_empty() {
        app
    } else if let Some(entry) = message.desktop_entry.as_deref() {
        let trimmed = entry.trim();
        if !trimmed.is_empty() {
            trimmed
        } else {
            "Notification"
        }
    } else {
        "Notification"
    }
}

#[derive(Clone, Debug)]
pub struct ArchivedNotice {
    pub id: u32,
    pub revision: u64,
    pub received_unix_ms: u64,
    pub app: String,
    pub summary: String,
    pub body: String,
    pub urgency: Urgency,
    pub critical: bool,
    pub app_icon: String,
    pub desktop_entry: Option<String>,
    pub icon_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    Expired = 1,
    Dismissed = 2,
    Requested = 3,
}

#[derive(Clone, Debug)]
pub struct ReceiveOutcome {
    pub id: u32,
    /// Evicted oldest active notification if an active burst exceeded `HISTORY_LIMIT`.
    pub superseded: Option<u32>,
    /// Evicted cached icon paths that are no longer referenced in history.
    pub evicted_icons: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct FinishOutcome {
    pub closed: Vec<(u32, CloseReason)>,
    pub evicted_icons: Vec<PathBuf>,
    pub history_changed: bool,
}

#[derive(Clone, Debug)]
pub struct InvokeOutcome {
    pub action_id: u32,
    pub closes: bool,
    pub finish: FinishOutcome,
}

pub fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

struct RecentlyClosed {
    closed_at: Instant,
    was_stage: Stage,
    was_hovered: bool,
    notice: Notice,
}

#[derive(Default)]
pub struct Inbox {
    /// Active notifications that landed "in a row" before the island went away.
    /// Index `0` is newest (`1/N`), index `len - 1` is oldest (`N/N`).
    active: VecDeque<Notice>,
    /// Live progress notifications. Each one is its own persistent bubble and never expires,
    /// auto-hides, or joins the normal burst stack until it completes (or reaches 100%).
    progress: VecDeque<Notice>,
    selected: usize,
    /// Notifications currently playing their auto-hide exit animation; hovering or clicking
    /// before the exit completes revives them back into `active` without archiving or closing.
    leaving: VecDeque<Notice>,
    leaving_selected: usize,
    /// Short-lived buffer of notices closed via `CloseNotification`, so close-then-notify
    /// clients (like Discord/Electron) still coalesce consecutive messages from the same sender.
    recently_closed: VecDeque<RecentlyClosed>,
    stage: Stage,
    compact_deadline: Option<Instant>,
    /// Armed if `stage == Stage::Expanded` without hover (e.g. tap/click fallback).
    expanded_leave_deadline: Option<Instant>,
    history: VecDeque<ArchivedNotice>,
    hovered: bool,
    last_id: u32,
    reserved_ids: HashSet<u32>,
    revision: u64,
}

impl Inbox {
    pub fn active(&self) -> Option<&Notice> {
        self.active.get(self.selected)
    }

    /// Persistent progress bubbles, newest first. Each gets its own card in the island.
    pub fn progress_notices(&self) -> impl Iterator<Item = &Notice> {
        self.progress.iter()
    }

    /// Returns the live persistent progress notice for `id`, if any.
    pub fn progress_notice(&self, id: u32) -> Option<&Notice> {
        self.progress.iter().find(|notice| notice.matches_id(id))
    }

    pub fn is_leaving(&self) -> bool {
        !self.leaving.is_empty()
    }

    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// Returns `(selected_zero_based, total)` for the active on-screen stack, where `0` is newest
    /// (`1/N`) and `total - 1` is oldest (`N/N`).
    pub fn stack_position(&self) -> Option<(usize, usize)> {
        (!self.active.is_empty()).then_some((self.selected, self.active.len()))
    }

    pub fn is_expanded(&self) -> bool {
        !self.active.is_empty() && self.stage == Stage::Expanded
    }

    /// Steps toward newer notifications (`←`: e.g. `2/4` -> `1/4`).
    pub fn select_prev(&mut self, now: Instant) -> bool {
        if self.active.is_empty() || self.selected == 0 {
            return false;
        }
        self.selected -= 1;
        if self.stage == Stage::Expanded && !self.hovered {
            self.expanded_leave_deadline = Some(now + EXPANDED_LEAVE_DELAY);
        }
        true
    }

    /// Steps toward older notifications (`→`: e.g. `1/4` -> `2/4`).
    pub fn select_next(&mut self, now: Instant) -> bool {
        if self.selected + 1 >= self.active.len() {
            return false;
        }
        self.selected += 1;
        if self.stage == Stage::Expanded && !self.hovered {
            self.expanded_leave_deadline = Some(now + EXPANDED_LEAVE_DELAY);
        }
        true
    }

    fn prune_recently_closed(&mut self, now: Instant) {
        self.recently_closed
            .retain(|entry| now.saturating_duration_since(entry.closed_at) <= CLIENT_CLOSE_COALESCE_WINDOW);
    }

    fn merge_into_active(
        &mut self,
        pos: usize,
        id: u32,
        revision: u64,
        mut message: Message,
        now: Instant,
        mut evicted_icons: Vec<PathBuf>,
    ) -> ReceiveOutcome {
        let new_timeout = message.timeout;
        {
            let current = &mut self.active[pos];
            current.pending_close_at = None;
            current.add_live_id(id);
            current.revision = revision;
            current.received_unix_ms = unix_time_ms();
            if let Some(segment) = message.take_body_segment(revision) {
                let incoming_trimmed = message.body.trim();
                current.body_segments.push(segment);
                if current.body_segments.len() > MAX_MERGED_SEGMENTS {
                    let excess = current.body_segments.len() - MAX_MERGED_SEGMENTS;
                    current.body_segments.drain(..excess);
                    current.message.body = current
                        .body_segments
                        .iter()
                        .map(|s| s.text.as_str())
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                } else if !incoming_trimmed.is_empty() {
                    if current.message.body.trim().is_empty() {
                        current.message.body = incoming_trimmed.to_owned();
                    } else {
                        let existing_trimmed = current.message.body.trim_end();
                        current.message.body = format!("{existing_trimmed}\n{incoming_trimmed}");
                    }
                }
            }
            if message.icon.is_some() {
                current.message.icon = message.icon;
            }
            if let Some(new_icon_path) = message.icon_path {
                if let Some(old_icon) = current.message.icon_path.replace(new_icon_path.clone()) {
                    if old_icon != new_icon_path {
                        evicted_icons.push(old_icon);
                    }
                }
            }
            if !message.app_icon.is_empty() {
                current.message.app_icon = message.app_icon;
            }
            if message.desktop_entry.is_some() {
                current.message.desktop_entry = message.desktop_entry;
            }
            if !message.actions.is_empty() {
                current.message.actions = message.actions;
                current.action_id = id;
            }
            current.message.urgency = current.message.urgency.max(message.urgency);
            current.message.critical |= message.critical;
            current.message.resident |= message.resident;
            current.message.transient &= message.transient;
            current.message.timeout = new_timeout;
        }

        // Promote the updated sender to front (`1/N`) unless the user is reading an older
        // notification (`2/N..N/N`), in which case preserve the card they are looking at.
        let browsing_older = self.stage == Stage::Expanded && self.selected > 0;
        if pos != 0 && !(browsing_older && pos == self.selected) {
            if let Some(updated) = self.active.remove(pos) {
                self.active.push_front(updated);
                if browsing_older {
                    if pos > self.selected {
                        self.selected = (self.selected + 1).min(self.active.len() - 1);
                    }
                } else {
                    self.selected = 0;
                }
            }
        }

        if self.hovered {
            self.stage = Stage::Expanded;
            self.compact_deadline = None;
            self.expanded_leave_deadline = None;
        } else {
            match self.stage {
                Stage::Expanded => {
                    self.expanded_leave_deadline = Some(now + EXPANDED_LEAVE_DELAY);
                }
                Stage::Compact => {
                    self.compact_deadline = Self::merged_compact_deadline(
                        self.compact_deadline,
                        new_timeout,
                        now,
                        false,
                    );
                }
            }
        }

        ReceiveOutcome {
            id,
            superseded: None,
            evicted_icons,
        }
    }

    /// Removes a normal card without closing/archiving it, repairing the stack selection.
    fn detach_active(&mut self, pos: usize) -> Option<Notice> {
        let notice = self.active.remove(pos)?;
        if self.active.is_empty() {
            self.selected = 0;
            self.hovered = false;
            self.stage = Stage::Compact;
            self.compact_deadline = None;
            self.expanded_leave_deadline = None;
        } else if pos < self.selected {
            self.selected -= 1;
        } else if self.selected >= self.active.len() {
            self.selected = self.active.len() - 1;
        }
        Some(notice)
    }

    /// Inserts a prepared card at the front of the normal stack and applies the usual
    /// burst/stage deadlines. Used when a progress bubble reports completion.
    fn push_active_notice(
        &mut self,
        mut notice: Notice,
        now: Instant,
        mut evicted_icons: Vec<PathBuf>,
    ) -> ReceiveOutcome {
        let id = notice.id;
        if let Some(pos) = self.history.iter().position(|h| h.id == id) {
            if let Some(removed) = self.history.remove(pos) {
                if let Some(icon) = removed.icon_path {
                    evicted_icons.push(icon);
                }
            }
        }
        if notice.message.timeout.is_none() {
            notice.message.timeout = Some(PROGRESS_COMPLETE_TIMEOUT);
        }
        let new_timeout = notice.message.timeout;
        let was_empty = self.active.is_empty();
        let browsing_older = !was_empty && self.stage == Stage::Expanded && self.selected > 0;

        self.active.push_front(notice);
        let mut superseded = None;
        if self.active.len() > HISTORY_LIMIT {
            if let Some(oldest) = self.active.pop_back() {
                superseded = Some(oldest.id);
                evicted_icons.extend(self.archive_notice(&oldest));
            }
        }

        if browsing_older {
            self.selected = (self.selected + 1).min(self.active.len().saturating_sub(1));
        } else {
            self.selected = 0;
        }

        if self.hovered {
            self.stage = Stage::Expanded;
            self.compact_deadline = None;
            self.expanded_leave_deadline = None;
        } else if was_empty {
            self.stage = Stage::Compact;
            self.compact_deadline = new_timeout.map(|dur| now + dur);
            self.expanded_leave_deadline = None;
        } else {
            match self.stage {
                Stage::Expanded => {
                    self.expanded_leave_deadline = Some(now + EXPANDED_LEAVE_DELAY);
                }
                Stage::Compact => {
                    self.compact_deadline = Self::merged_compact_deadline(
                        self.compact_deadline,
                        new_timeout,
                        now,
                        false,
                    );
                }
            }
        }

        ReceiveOutcome {
            id,
            superseded,
            evicted_icons,
        }
    }

    pub fn receive(&mut self, replaces_id: u32, mut message: Message, now: Instant) -> ReceiveOutcome {
        let (_, flushed_outcome) = self.flush_pending_closes(now);
        self.prune_recently_closed(now);
        let id = self.notification_id(replaces_id);
        self.revision = self.revision.wrapping_add(1);
        let revision = self.revision;
        let mut evicted_icons = flushed_outcome.evicted_icons;

        // A `value` hint alone means "never expire" in the freedesktop spec, but a bar at
        // 100% represents a finished process and may leave the screen like any completion.
        if message.progress == Some(100) && message.timeout.is_none() {
            message.timeout = Some(PROGRESS_COMPLETE_TIMEOUT);
        }
        let wants_progress = message.is_live_progress();
        // Once a notification owns the progress lane, later synchronous updates (for
        // example a "Cancelling…" snapshot that omits the `value` hint) keep it there
        // until a genuine completion notification arrives.
        let stays_progress =
            wants_progress || (message.synchronous && message.progress != Some(100));

        // 1. Update an existing persistent progress bubble by ID.
        if let Some(pos) = self.progress.iter().position(|n| n.matches_id(id)) {
            let mut notice = self.progress.remove(pos).expect("progress index is valid");
            let _ = notice.replace_with(id, revision, message, &mut evicted_icons);
            if stays_progress {
                self.progress.insert(pos, notice);
                return ReceiveOutcome {
                    id,
                    superseded: None,
                    evicted_icons,
                };
            }
            // Completion: the process is done, so the final card can live in the normal
            // stack and auto-hide with the rest of the alerts.
            return self.push_active_notice(notice, now, evicted_icons);
        }

        // 2. A new (or restarted) progress bubble. Detach a same-ID normal card if present.
        if wants_progress {
            if let Some(pos) = self.active.iter().position(|n| n.matches_id(id)) {
                let mut notice = self.detach_active(pos).expect("active index is valid");
                let _ = notice.replace_with(id, revision, message, &mut evicted_icons);
                self.progress.push_front(notice);
            } else {
                self.progress.push_front(Notice::new(id, revision, message));
            }
            return ReceiveOutcome {
                id,
                superseded: None,
                evicted_icons,
            };
        }

        // 3. If `id` matches an already-active notification:
        // - For chat/sender updates sharing a tag (`replaces_id` from Electron/Discord) with the
        //   same non-empty sender and non-empty body (and not a synchronous/progress OSD), append
        //   underneath instead of wiping out the earlier message.
        // - Otherwise overwrite in place (OSDs, title changes, progress completion).
        if let Some(pos) = self.active.iter().position(|n| n.matches_id(id)) {
            let should_append = !message.synchronous
                && self.active[pos].can_coalesce(&message)
                && !self.active[pos].body_segments.is_empty()
                && message.has_body();
            if should_append {
                return self.merge_into_active(pos, id, revision, message, now, evicted_icons);
            }

            let new_timeout =
                self.active[pos].replace_with(id, revision, message, &mut evicted_icons);
            if self.hovered {
                self.stage = Stage::Expanded;
                self.compact_deadline = None;
                self.expanded_leave_deadline = None;
            } else {
                match self.stage {
                    Stage::Expanded => {
                        self.expanded_leave_deadline = Some(now + EXPANDED_LEAVE_DELAY);
                    }
                    Stage::Compact => {
                        self.compact_deadline =
                            Self::merged_compact_deadline(self.compact_deadline, new_timeout, now, false);
                    }
                }
            }
            return ReceiveOutcome {
                id,
                superseded: None,
                evicted_icons,
            };
        }

        // Remove any older archived entry sharing the incoming ID.
        if let Some(pos) = self.history.iter().position(|h| h.id == id) {
            if let Some(removed) = self.history.remove(pos) {
                if let Some(icon) = removed.icon_path {
                    evicted_icons.push(icon);
                }
            }
        }

        // Coalesce notifications from the same sender (same app + non-empty summary) into the
        // existing active notification — even when the client passes a non-zero `replaces_id`
        // (Electron/libnotify generates unique non-zero `GQuark` replaces_ids per notification).
        if !message.synchronous {
            if let Some(pos) = self.active.iter().position(|n| n.can_coalesce(&message)) {
                return self.merge_into_active(pos, id, revision, message, now, evicted_icons);
            }

            // Also coalesce if the client just called `CloseNotification` right before `Notify`
            // for the same sender within `CLIENT_CLOSE_COALESCE_WINDOW`.
            if let Some(rc_pos) = self
                .recently_closed
                .iter()
                .position(|entry| entry.notice.can_coalesce(&message))
            {
                if let Some(mut entry) = self.recently_closed.remove(rc_pos) {
                    let was_empty = self.active.is_empty();
                    entry.notice.live_ids.clear();
                    entry.notice.add_live_id(id);
                    if was_empty {
                        self.stage = entry.was_stage;
                        self.hovered = entry.was_hovered;
                        self.selected = 0;
                        self.active.push_front(entry.notice);
                        return self.merge_into_active(0, id, revision, message, now, evicted_icons);
                    } else {
                        let browsing_older = self.stage == Stage::Expanded && self.selected > 0;
                        self.active.push_front(entry.notice);
                        if browsing_older {
                            self.selected = (self.selected + 1).min(self.active.len() - 1);
                        } else {
                            self.selected = 0;
                        }
                        return self.merge_into_active(0, id, revision, message, now, evicted_icons);
                    }
                }
            }
        }

        let was_empty = self.active.is_empty();
        // If the user is actively browsing older notifications in the expanded box (`2/N..N/N`),
        // keep them on the notification they are currently reading rather than jumping to `1/N`.
        let browsing_older = !was_empty && self.stage == Stage::Expanded && self.selected > 0;
        let new_timeout = message.timeout;

        self.active.push_front(Notice::new(id, revision, message));

        let mut superseded = None;
        if self.active.len() > HISTORY_LIMIT {
            if let Some(oldest) = self.active.pop_back() {
                superseded = Some(oldest.id);
                evicted_icons.extend(self.archive_notice(&oldest));
            }
        }

        if browsing_older {
            self.selected = (self.selected + 1).min(self.active.len().saturating_sub(1));
        } else {
            self.selected = 0;
        }

        if self.hovered {
            self.stage = Stage::Expanded;
            self.compact_deadline = None;
            self.expanded_leave_deadline = None;
        } else if was_empty {
            self.stage = Stage::Compact;
            self.compact_deadline = new_timeout.map(|dur| now + dur);
            self.expanded_leave_deadline = None;
        } else {
            match self.stage {
                Stage::Expanded => {
                    self.expanded_leave_deadline = Some(now + EXPANDED_LEAVE_DELAY);
                }
                Stage::Compact => {
                    self.compact_deadline =
                        Self::merged_compact_deadline(self.compact_deadline, new_timeout, now, false);
                }
            }
        }

        ReceiveOutcome {
            id,
            superseded,
            evicted_icons,
        }
    }

    fn merged_compact_deadline(
        existing: Option<Instant>,
        timeout: Option<Duration>,
        now: Instant,
        was_empty: bool,
    ) -> Option<Instant> {
        if was_empty {
            return timeout.map(|dur| now + dur);
        }
        match (existing, timeout) {
            (None, _) | (_, None) => None,
            (Some(prev), Some(dur)) => Some(prev.max(now + dur)),
        }
    }

    /// Expands the active compact pill into the full notification box (click/tap fallback),
    /// or revives a leaving notification stack into the expanded box.
    pub fn expand(&mut self, now: Instant) -> bool {
        if self.active.is_empty() {
            if self.leaving.is_empty() {
                return false;
            }
            self.active = std::mem::take(&mut self.leaving);
            self.selected = self
                .leaving_selected
                .min(self.active.len().saturating_sub(1));
            self.leaving_selected = 0;
            self.stage = Stage::Expanded;
            self.compact_deadline = None;
            self.expanded_leave_deadline = if self.hovered {
                None
            } else {
                Some(now + EXPANDED_LEAVE_DELAY)
            };
            return true;
        }
        if self.stage == Stage::Expanded {
            return false;
        }
        self.stage = Stage::Expanded;
        self.expanded_leave_deadline = if self.hovered {
            None
        } else {
            Some(now + EXPANDED_LEAVE_DELAY)
        };
        true
    }

    pub fn hover(&mut self, hovered: bool, now: Instant) {
        if self.active.is_empty() {
            if hovered && !self.leaving.is_empty() {
                // Revive a leaving notification stack mid-exit directly into Expanded view.
                self.active = std::mem::take(&mut self.leaving);
                self.selected = self
                    .leaving_selected
                    .min(self.active.len().saturating_sub(1));
                self.leaving_selected = 0;
                self.hovered = true;
                self.stage = Stage::Expanded;
                self.compact_deadline = None;
                self.expanded_leave_deadline = None;
                return;
            }
            self.hovered = false;
            return;
        }
        if self.hovered == hovered {
            return;
        }
        self.hovered = hovered;
        match self.stage {
            Stage::Compact => {
                if hovered {
                    // Hovering over the compact pill opens the full notification box immediately
                    // and cancels any pending disappear timer.
                    self.stage = Stage::Expanded;
                    self.compact_deadline = None;
                    self.expanded_leave_deadline = None;
                }
            }
            Stage::Expanded => {
                if hovered {
                    self.expanded_leave_deadline = None;
                } else {
                    // Unhovering collapses back into the compact pill and starts a fresh 5s
                    // countdown to disappear (reset if hovered again before it elapses).
                    self.stage = Stage::Compact;
                    self.compact_deadline = Some(now + EXPANDED_LEAVE_DELAY);
                    self.expanded_leave_deadline = None;
                }
            }
        }
    }

    fn stage_deadline(&self) -> Option<Instant> {
        if self.active.is_empty() {
            return None;
        }
        match self.stage {
            Stage::Compact => self.compact_deadline,
            Stage::Expanded => self.expanded_leave_deadline,
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.active.is_empty() && self.progress.is_empty() {
            return None;
        }
        let stage_deadline = self.stage_deadline();
        let pending_close = self
            .active
            .iter()
            .chain(self.progress.iter())
            .filter_map(|n| n.pending_close_at)
            .min();
        match (stage_deadline, pending_close) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Removes any active notices whose client-close visual hold (`CLIENT_CLOSE_HOLD`) has
    /// elapsed without a follow-up replacement from the same sender.
    pub fn flush_pending_closes(&mut self, now: Instant) -> (bool, FinishOutcome) {
        let mut flushed = false;
        let mut evicted_icons = Vec::new();
        let was_stage = self.stage;
        let was_hovered = self.hovered;

        let mut idx = self.active.len();
        while idx > 0 {
            idx -= 1;
            let expired = self.active[idx]
                .pending_close_at
                .is_some_and(|deadline| deadline <= now);
            if !expired {
                continue;
            }
            let Some(mut notice) = self.active.remove(idx) else {
                continue;
            };
            flushed = true;
            notice.pending_close_at = None;
            if self.active.is_empty() {
                self.selected = 0;
                self.hovered = false;
                self.stage = Stage::Compact;
                self.compact_deadline = None;
                self.expanded_leave_deadline = None;
            } else if idx < self.selected {
                self.selected -= 1;
            } else if self.selected >= self.active.len() {
                self.selected = self.active.len() - 1;
            }

            if let Some(icon) = notice.message.icon_path.take() {
                let still_referenced = self
                    .history
                    .iter()
                    .any(|h| h.icon_path.as_ref() == Some(&icon));
                if !still_referenced {
                    evicted_icons.push(icon);
                }
            }
            if !notice.message.summary.trim().is_empty() {
                self.recently_closed.push_front(RecentlyClosed {
                    closed_at: now,
                    was_stage,
                    was_hovered,
                    notice,
                });
                while self.recently_closed.len() > 16 {
                    self.recently_closed.pop_back();
                }
            }
        }

        // Progress bubbles can also be closed by their client. They use the same short visual
        // hold so a close-then-next-update burst coalesces without a close/reopen twitch.
        let mut idx = self.progress.len();
        while idx > 0 {
            idx -= 1;
            let expired = self.progress[idx]
                .pending_close_at
                .is_some_and(|deadline| deadline <= now);
            if !expired {
                continue;
            }
            let Some(mut notice) = self.progress.remove(idx) else {
                continue;
            };
            flushed = true;
            notice.pending_close_at = None;
            if let Some(icon) = notice.message.icon_path.take() {
                let still_referenced = self
                    .history
                    .iter()
                    .any(|h| h.icon_path.as_ref() == Some(&icon));
                if !still_referenced {
                    evicted_icons.push(icon);
                }
            }
            if !notice.message.summary.trim().is_empty() {
                self.recently_closed.push_front(RecentlyClosed {
                    closed_at: now,
                    was_stage,
                    was_hovered,
                    notice,
                });
                while self.recently_closed.len() > 16 {
                    self.recently_closed.pop_back();
                }
            }
        }

        (
            flushed,
            FinishOutcome {
                closed: Vec::new(),
                evicted_icons,
                history_changed: false,
            },
        )
    }

    /// Transitions an expired active stack into `leaving` so the user can still hover/revive
    /// it while the exit animation plays. Call `finish_leaving()` once the exit animation ends.
    pub fn begin_expire(&mut self, now: Instant) -> bool {
        let should_expire = self
            .stage_deadline()
            .is_some_and(|deadline| deadline <= now);
        if !should_expire || self.active.is_empty() {
            return false;
        }
        self.leaving = std::mem::take(&mut self.active);
        self.leaving_selected = self.selected;
        self.selected = 0;
        self.hovered = false;
        self.stage = Stage::Compact;
        self.compact_deadline = None;
        self.expanded_leave_deadline = None;
        true
    }

    /// Finalizes any leaving notification stack once its exit animation finishes (or when
    /// superseded by a new notification), archiving non-transient items into history.
    pub fn finish_leaving(&mut self) -> FinishOutcome {
        if self.leaving.is_empty() {
            return FinishOutcome::default();
        }
        let drained: Vec<Notice> = self.leaving.drain(..).collect();
        self.leaving_selected = 0;
        self.finalize_notices(drained, CloseReason::Expired, true)
    }

    #[cfg(test)]
    pub fn expire(&mut self, now: Instant) -> FinishOutcome {
        if !self.begin_expire(now) {
            return FinishOutcome::default();
        }
        self.finish_leaving()
    }

    /// Hides the active notification stack (e.g. outside click, cursor leave expiry, or
    /// `janodi hide`), archiving non-transient notifications into history.
    pub fn hide_active(&mut self) -> FinishOutcome {
        if self.active.is_empty() {
            return self.finish_leaving();
        }
        self.finish_all_active(CloseReason::Expired, true)
    }

    /// User clicked the `×` dismiss button on the expanded notification box.
    pub fn dismiss(&mut self) -> FinishOutcome {
        if self.active.is_empty() {
            return self.finish_leaving();
        }
        self.finish_all_active(CloseReason::Dismissed, true)
    }

    pub fn close_from_client(&mut self, id: u32, now: Instant) -> FinishOutcome {
        self.prune_recently_closed(now);
        if let Some(pos) = self.progress.iter().position(|n| n.live_ids.contains(&id)) {
            let notice = &mut self.progress[pos];
            notice.live_ids.retain(|&live_id| live_id != id);
            if notice.action_id == id {
                if let Some(&latest) = notice.live_ids.last() {
                    notice.action_id = latest;
                }
            }
            if notice.live_ids.is_empty() {
                // The client is done; keep the visual hold so an immediate final Notify can
                // replace this bubble in place without a close/reopen twitch.
                notice.pending_close_at = Some(now + CLIENT_CLOSE_HOLD);
            }
            return FinishOutcome {
                closed: vec![(id, CloseReason::Requested)],
                evicted_icons: Vec::new(),
                history_changed: false,
            };
        }
        if let Some(pos) = self.active.iter().position(|n| n.live_ids.contains(&id)) {
            let notice = &mut self.active[pos];
            notice.live_ids.retain(|&live_id| live_id != id);
            if notice.action_id == id {
                if let Some(&latest) = notice.live_ids.last() {
                    notice.action_id = latest;
                }
            }
            if notice.live_ids.is_empty() {
                // Keep the card visually intact for `CLIENT_CLOSE_HOLD` so close-then-notify
                // clients (Discord / Electron) coalesce smoothly without twitching closed.
                notice.pending_close_at = Some(now + CLIENT_CLOSE_HOLD);
            }
            return FinishOutcome {
                closed: vec![(id, CloseReason::Requested)],
                evicted_icons: Vec::new(),
                history_changed: false,
            };
        }
        if let Some(pos) = self.leaving.iter().position(|n| n.live_ids.contains(&id)) {
            if self.leaving[pos].live_ids.len() > 1 {
                let notice = &mut self.leaving[pos];
                notice.live_ids.retain(|&live_id| live_id != id);
                if notice.action_id == id {
                    if let Some(&latest) = notice.live_ids.last() {
                        notice.action_id = latest;
                    }
                }
                return FinishOutcome {
                    closed: vec![(id, CloseReason::Requested)],
                    evicted_icons: Vec::new(),
                    history_changed: false,
                };
            }
            return self.remove_leaving_at(pos, CloseReason::Requested, false);
        }
        FinishOutcome::default()
    }

    pub fn invoke(&mut self, id: u32, revision: u64, key: &str) -> Option<InvokeOutcome> {
        if let Some(pos) = self.progress.iter().position(|n| {
            n.matches_id(id)
                && n.pending_close_at.is_none()
                && (n.actions_since..=n.revision).contains(&revision)
                && n.message.actions.iter().any(|action| action.key == key)
        }) {
            let notice = &self.progress[pos];
            // Progress bubbles are locked: invoking "Stop" asks the worker to cancel, but the
            // bubble itself stays until the process reports completion (or 100%).
            return Some(InvokeOutcome {
                action_id: notice.action_id,
                closes: false,
                finish: FinishOutcome::default(),
            });
        }
        let pos = self.active.iter().position(|n| {
            n.matches_id(id)
                && n.revision == revision
                && n.message.actions.iter().any(|action| action.key == key)
        })?;
        let action_id = self.active[pos].action_id;
        if self.active[pos].message.resident {
            if self.stage == Stage::Compact {
                self.compact_deadline = None;
            }
            Some(InvokeOutcome {
                action_id,
                closes: false,
                finish: FinishOutcome::default(),
            })
        } else {
            let finish = self.remove_active_at(pos, CloseReason::Dismissed, true);
            Some(InvokeOutcome {
                action_id,
                closes: true,
                finish,
            })
        }
    }

    pub fn count(&self, older_only: bool) -> usize {
        let active_persisted = if older_only {
            0
        } else {
            self.active
                .iter()
                .chain(self.leaving.iter())
                .chain(self.progress.iter())
                .filter(|n| !n.message.transient)
                .count()
        };
        self.history.len() + active_persisted
    }

    pub fn history_entries(&self, older_only: bool, now_unix_ms: u64) -> Vec<HistoryEntry> {
        let extra = if older_only {
            0
        } else {
            self.active.len() + self.leaving.len() + self.progress.len()
        };
        let mut out = Vec::with_capacity(self.history.len() + extra);
        if !older_only {
            for active in self
                .active
                .iter()
                .chain(self.leaving.iter())
                .chain(self.progress.iter())
            {
                if !active.message.transient {
                    out.push(HistoryEntry {
                        id: active.id,
                        revision: active.revision,
                        app: display_app(&active.message.app),
                        summary: active.message.summary.trim().to_owned(),
                        body: active.message.body.trim().to_owned(),
                        urgency: active.message.urgency,
                        critical: active.message.critical,
                        timestamp_ms: active.received_unix_ms,
                        age_secs: now_unix_ms.saturating_sub(active.received_unix_ms) / 1000,
                        active: true,
                        app_icon: active.message.app_icon.clone(),
                        desktop_entry: active.message.desktop_entry.clone(),
                        icon_path: active
                            .message
                            .icon_path
                            .as_ref()
                            .map(|p| p.to_string_lossy().into_owned()),
                    });
                }
            }
        }
        for item in &self.history {
            out.push(HistoryEntry {
                id: item.id,
                revision: item.revision,
                app: display_app(&item.app),
                summary: item.summary.trim().to_owned(),
                body: item.body.trim().to_owned(),
                urgency: item.urgency,
                critical: item.critical,
                timestamp_ms: item.received_unix_ms,
                age_secs: now_unix_ms.saturating_sub(item.received_unix_ms) / 1000,
                active: false,
                app_icon: item.app_icon.clone(),
                desktop_entry: item.desktop_entry.clone(),
                icon_path: item
                    .icon_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
            });
        }
        out
    }

    pub fn clear_history(&mut self) -> (usize, Vec<PathBuf>) {
        let removed_count = self.history.len();
        let icons = self
            .history
            .drain(..)
            .filter_map(|item| item.icon_path)
            .collect();
        (removed_count, icons)
    }

    pub fn remove_entry(&mut self, id: u32) -> (bool, FinishOutcome) {
        if let Some(pos) = self.active.iter().position(|n| n.matches_id(id)) {
            let outcome = self.remove_active_at(pos, CloseReason::Dismissed, false);
            return (true, outcome);
        }
        if let Some(pos) = self.leaving.iter().position(|n| n.matches_id(id)) {
            let outcome = self.remove_leaving_at(pos, CloseReason::Dismissed, false);
            return (true, outcome);
        }
        if let Some(pos) = self.history.iter().position(|h| h.id == id) {
            let mut evicted = Vec::new();
            if let Some(removed) = self.history.remove(pos) {
                if let Some(icon) = removed.icon_path {
                    evicted.push(icon);
                }
            }
            return (
                true,
                FinishOutcome {
                    closed: Vec::new(),
                    evicted_icons: evicted,
                    history_changed: true,
                },
            );
        }
        (false, FinishOutcome::default())
    }

    fn remove_active_at(
        &mut self,
        pos: usize,
        reason: CloseReason,
        archive: bool,
    ) -> FinishOutcome {
        let Some(notice) = self.active.remove(pos) else {
            return FinishOutcome::default();
        };
        if self.active.is_empty() {
            self.selected = 0;
            self.hovered = false;
            self.stage = Stage::Compact;
            self.compact_deadline = None;
            self.expanded_leave_deadline = None;
        } else if pos < self.selected {
            self.selected -= 1;
        } else if self.selected >= self.active.len() {
            self.selected = self.active.len() - 1;
        }

        self.finalize_single(notice, reason, archive)
    }

    fn remove_leaving_at(
        &mut self,
        pos: usize,
        reason: CloseReason,
        archive: bool,
    ) -> FinishOutcome {
        let Some(notice) = self.leaving.remove(pos) else {
            return FinishOutcome::default();
        };
        if self.leaving.is_empty() {
            self.leaving_selected = 0;
        } else if pos < self.leaving_selected {
            self.leaving_selected -= 1;
        } else if self.leaving_selected >= self.leaving.len() {
            self.leaving_selected = self.leaving.len() - 1;
        }

        self.finalize_single(notice, reason, archive)
    }

    fn finalize_single(
        &mut self,
        notice: Notice,
        reason: CloseReason,
        archive: bool,
    ) -> FinishOutcome {
        let closed: Vec<_> = notice
            .live_ids
            .iter()
            .copied()
            .map(|id| (id, reason))
            .collect();
        let mut evicted_icons = Vec::new();
        let mut history_changed = false;
        if archive && !notice.message.transient {
            evicted_icons.extend(self.archive_notice(&notice));
            history_changed = true;
        } else if let Some(icon) = notice.message.icon_path {
            let still_referenced = self
                .history
                .iter()
                .any(|h| h.icon_path.as_ref() == Some(&icon));
            if !still_referenced {
                evicted_icons.push(icon);
            }
        }
        FinishOutcome {
            closed,
            evicted_icons,
            history_changed,
        }
    }

    fn finish_all_active(&mut self, reason: CloseReason, archive: bool) -> FinishOutcome {
        if self.active.is_empty() {
            return FinishOutcome::default();
        }
        let drained: Vec<Notice> = self.active.drain(..).collect();
        self.selected = 0;
        self.hovered = false;
        self.stage = Stage::Compact;
        self.compact_deadline = None;
        self.expanded_leave_deadline = None;

        self.finalize_notices(drained, reason, archive)
    }

    fn finalize_notices(
        &mut self,
        drained: Vec<Notice>,
        reason: CloseReason,
        archive: bool,
    ) -> FinishOutcome {
        let mut closed = Vec::with_capacity(drained.len());
        let mut evicted_icons = Vec::new();
        let mut history_changed = false;

        // Archive from oldest (`back`) to newest (`front`) so `history[0]` remains newest-first.
        for notice in drained.into_iter().rev() {
            for &id in &notice.live_ids {
                closed.push((id, reason));
            }
            if archive && !notice.message.transient {
                evicted_icons.extend(self.archive_notice(&notice));
                history_changed = true;
            } else if let Some(icon) = notice.message.icon_path {
                evicted_icons.push(icon);
            }
        }
        // Reverse `closed` so D-Bus signals fire in newest-or-natural order consistently.
        closed.reverse();

        FinishOutcome {
            closed,
            evicted_icons,
            history_changed,
        }
    }

    fn archive_notice(&mut self, notice: &Notice) -> Vec<PathBuf> {
        let mut evicted = Vec::new();
        if notice.message.transient {
            if let Some(icon) = &notice.message.icon_path {
                evicted.push(icon.clone());
            }
            return evicted;
        }
        if let Some(pos) = self.history.iter().position(|h| h.id == notice.id) {
            if let Some(old) = self.history.remove(pos) {
                if old.icon_path != notice.message.icon_path {
                    if let Some(icon) = old.icon_path {
                        evicted.push(icon);
                    }
                }
            }
        }
        self.history.push_front(notice.to_archived());
        while self.history.len() > HISTORY_LIMIT {
            if let Some(oldest) = self.history.pop_back() {
                if let Some(icon) = oldest.icon_path {
                    evicted.push(icon);
                }
            }
        }
        evicted
    }

    fn notification_id(&mut self, replaces_id: u32) -> u32 {
        if replaces_id != 0 {
            if replaces_id > self.last_id {
                if self.reserved_ids.len() >= 4096 {
                    let floor = self.last_id;
                    self.reserved_ids.retain(|&id| id > floor);
                    if self.reserved_ids.len() >= 4096 {
                        self.reserved_ids.clear();
                    }
                }
                self.reserved_ids.insert(replaces_id);
            }
            return replaces_id;
        }
        loop {
            self.last_id = self.last_id.wrapping_add(1).max(1);
            let in_use = self.active.iter().any(|n| n.matches_id(self.last_id))
                || self.leaving.iter().any(|n| n.matches_id(self.last_id))
                || self.progress.iter().any(|n| n.matches_id(self.last_id))
                || self.history.iter().any(|h| h.id == self.last_id);
            if !self.reserved_ids.remove(&self.last_id) && !in_use {
                return self.last_id;
            }
        }
    }
}

fn display_app(app: &str) -> String {
    let trimmed = app.trim();
    if trimmed.is_empty() {
        String::from("Notification")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(app: &str, summary: &str, secs: u64) -> Message {
        Message {
            app: app.into(),
            summary: summary.into(),
            timeout: Some(Duration::from_secs(secs)),
            ..Message::default()
        }
    }

    #[test]
    fn notifications_in_a_row_stack_newest_first_and_stay_still_when_browsing_older_ones() {
        let t0 = Instant::now();
        let mut inbox = Inbox::default();
        let first = inbox.receive(0, msg("Discord", "Oldest (4/4)", 5), t0);
        assert_eq!(first.superseded, None);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.active().unwrap().id, first.id);
        assert_eq!(inbox.stage(), Stage::Compact);

        // Second notification lands before the first expired -> stacked in a row, newest at 1/2.
        let second = inbox.receive(0, msg("Messages", "Second (3/4)", 5), t0 + Duration::from_secs(1));
        assert_eq!(second.superseded, None);
        assert_eq!(inbox.stack_position(), Some((0, 2)));
        assert_eq!(inbox.active().unwrap().id, second.id);

        // Hover to open the box at 1/2 (newest); third notification arrives while viewing 1/2 ->
        // auto-shows newest at 1/3 since user was not browsing older notifications yet.
        inbox.hover(true, t0 + Duration::from_millis(1200));
        assert_eq!(inbox.stage(), Stage::Expanded);
        let third = inbox.receive(0, msg("Mail", "Third (2/4)", 5), t0 + Duration::from_millis(1500));
        assert_eq!(inbox.stack_position(), Some((0, 3)));
        assert_eq!(inbox.active().unwrap().id, third.id);

        // User clicks `→` (`select_next`) to browse older notifications: 1/3 -> 2/3 (`second`).
        assert!(!inbox.select_prev(t0 + Duration::from_secs(2)));
        assert!(inbox.select_next(t0 + Duration::from_secs(2)));
        assert_eq!(inbox.stack_position(), Some((1, 3)));
        assert_eq!(inbox.active().unwrap().id, second.id);

        // Fourth notification arrives while browsing `second` (2/3) -> must NOT auto-switch to
        // newest; user stays on `second`, which is now 3/4!
        let fourth = inbox.receive(0, msg("Files", "Newest (1/4)", 5), t0 + Duration::from_millis(2500));
        assert_eq!(inbox.stack_position(), Some((2, 4)));
        assert_eq!(inbox.active().unwrap().id, second.id);

        // Stepping `→` reaches 4/4 (`first`), and clamps at the end.
        assert!(inbox.select_next(t0 + Duration::from_secs(3)));
        assert_eq!(inbox.stack_position(), Some((3, 4)));
        assert_eq!(inbox.active().unwrap().id, first.id);
        assert!(!inbox.select_next(t0 + Duration::from_secs(3)));

        // Stepping `←` back to 1/4 (`fourth`).
        assert!(inbox.select_prev(t0 + Duration::from_secs(3)));
        assert!(inbox.select_prev(t0 + Duration::from_secs(3)));
        assert!(inbox.select_prev(t0 + Duration::from_secs(3)));
        assert_eq!(inbox.stack_position(), Some((0, 4)));
        assert_eq!(inbox.active().unwrap().id, fourth.id);

        // History query with `older_only = false` lists all 4 active newest-first; `older_only = true` is empty until hidden.
        assert_eq!(inbox.history_entries(true, unix_time_ms()).len(), 0);
        let all = inbox.history_entries(false, unix_time_ms());
        assert_eq!(
            all.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![fourth.id, third.id, second.id, first.id]
        );
        assert!(all.iter().all(|e| e.active));

        // Hiding archives the entire burst newest-first; the next notification starts fresh at 1/1.
        let hidden = inbox.hide_active();
        assert_eq!(hidden.closed.len(), 4);
        assert!(inbox.active().is_none());
        let archived = inbox.history_entries(true, unix_time_ms());
        assert_eq!(
            archived.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![fourth.id, third.id, second.id, first.id]
        );

        let fresh = inbox.receive(0, msg("Signal", "Fresh", 5), t0 + Duration::from_secs(10));
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.active().unwrap().id, fresh.id);
    }

    #[test]
    fn expanded_box_collapses_on_unhover_and_hides_after_5s_or_reexpands_on_rehover() {
        let t0 = Instant::now();
        let mut inbox = Inbox::default();
        let out = inbox.receive(0, msg("Discord", "Bob", 5), t0);
        assert_eq!(inbox.stage(), Stage::Compact);

        // Hovering the compact pill expands into the full notification view immediately.
        inbox.hover(true, t0 + Duration::from_millis(200));
        assert_eq!(inbox.stage(), Stage::Expanded);
        assert!(!inbox.expand(t0 + Duration::from_millis(250)));
        // While hovered, there is no expiry deadline even after the original 5s timeout.
        assert_eq!(inbox.next_deadline(), None);
        assert!(inbox.expire(t0 + Duration::from_secs(10)).closed.is_empty());

        // Cursor leaves at t = 10s -> collapses to compact pill and starts 5s countdown.
        let t_leave = t0 + Duration::from_secs(10);
        inbox.hover(false, t_leave);
        assert_eq!(inbox.stage(), Stage::Compact);
        assert_eq!(inbox.next_deadline(), Some(t_leave + EXPANDED_LEAVE_DELAY));

        // Re-entering at +3.0s resets the timer and re-expands into full view.
        inbox.hover(true, t_leave + Duration::from_millis(3000));
        assert_eq!(inbox.stage(), Stage::Expanded);
        assert_eq!(inbox.next_deadline(), None);

        // Leaving again collapses to compact pill and staying out for 5s hides & archives it.
        let t_leave2 = t0 + Duration::from_secs(14);
        inbox.hover(false, t_leave2);
        assert_eq!(inbox.stage(), Stage::Compact);
        assert!(inbox
            .expire(t_leave2 + Duration::from_millis(4999))
            .closed
            .is_empty());
        let expired = inbox.expire(t_leave2 + EXPANDED_LEAVE_DELAY);
        assert_eq!(expired.closed, vec![(out.id, CloseReason::Expired)]);
        assert!(inbox.active().is_none());
        assert_eq!(inbox.count(true), 1);

        // Outside click / hide_active hides immediately and keeps the entry in history.
        let second = inbox.receive(0, msg("Files", "Copied", 5), t0 + Duration::from_secs(20));
        inbox.hover(true, t0 + Duration::from_secs(20));
        assert_eq!(inbox.stage(), Stage::Expanded);
        let hidden = inbox.hide_active();
        assert_eq!(hidden.closed, vec![(second.id, CloseReason::Expired)]);
        assert!(inbox.active().is_none());
        assert_eq!(inbox.count(true), 2);
    }

    #[test]
    fn invoking_or_removing_one_notification_in_stack_preserves_remaining_items() {
        let now = Instant::now();
        let mut inbox = Inbox::default();
        let make = |summary: &str, resident: bool| Message {
            app: "Player".into(),
            summary: summary.into(),
            actions: vec![Action {
                key: "default".into(),
                label: "Open".into(),
            }],
            resident,
            timeout: Some(Duration::from_secs(5)),
            ..Message::default()
        };
        let n1 = inbox.receive(0, make("One", false), now);
        let n2 = inbox.receive(0, make("Two", false), now + Duration::from_millis(200));
        inbox.hover(true, now + Duration::from_millis(300));
        assert_eq!(inbox.stack_position(), Some((0, 2)));
        assert_eq!(inbox.active().unwrap().id, n2.id);

        // Invoke action on `n2` (1/2) -> removes only `n2` and leaves `n1` as 1/1!
        let rev2 = inbox.active().unwrap().revision;
        assert!(inbox.invoke(n2.id, rev2, "default").unwrap().closes);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.active().unwrap().id, n1.id);
        assert_eq!(inbox.stage(), Stage::Expanded);

        // In-place replacement preserves ID and rejects stale revision actions.
        let prev_rev1 = inbox.active().unwrap().revision;
        let replaced = inbox.receive(n1.id, make("One updated", true), now + Duration::from_secs(1));
        assert_eq!(replaced.id, n1.id);
        assert_eq!(inbox.stage(), Stage::Expanded);
        assert!(inbox.invoke(n1.id, prev_rev1, "default").is_none());

        let cur_rev1 = inbox.active().unwrap().revision;
        assert!(!inbox.invoke(n1.id, cur_rev1, "default").unwrap().closes);
        let t_close = now + Duration::from_secs(2);
        assert_eq!(
            inbox.close_from_client(n1.id, t_close).closed,
            vec![(n1.id, CloseReason::Requested)]
        );
        // Visually held during `CLIENT_CLOSE_HOLD`, then removed cleanly once it elapses.
        assert!(inbox.active().is_some());
        assert_eq!(inbox.next_deadline(), Some(t_close + CLIENT_CLOSE_HOLD));
        assert!(inbox.flush_pending_closes(t_close + CLIENT_CLOSE_HOLD).0);
        assert!(inbox.active().is_none());
    }

    #[test]
    fn transient_messages_do_not_persist_and_history_management_works() {
        let now = Instant::now();
        let mut inbox = Inbox::default();
        let mut transient = msg("Volume", "65%", 2);
        transient.transient = true;
        let t_id = inbox.receive(0, transient, now).id;
        assert_eq!(
            inbox.expire(now + Duration::from_secs(2)).closed,
            vec![(t_id, CloseReason::Expired)]
        );
        assert_eq!(inbox.count(false), 0);

        let a = inbox.receive(0, msg("AppA", "One", 5), now).id;
        let b = inbox.receive(0, msg("AppB", "Two", 5), now + Duration::from_secs(1)).id;
        let _ = inbox.hide_active();
        assert_eq!(inbox.count(true), 2);
        assert!(inbox.remove_entry(a).0);
        assert_eq!(inbox.count(true), 1);
        assert_eq!(inbox.history_entries(true, unix_time_ms())[0].id, b);
        let (cleared, _) = inbox.clear_history();
        assert_eq!(cleared, 1);
        assert_eq!(inbox.count(false), 0);
    }

    #[test]
    fn hover_or_click_revives_leaving_stack_and_finishing_archives_if_not_revived() {
        let t0 = Instant::now();
        let mut inbox = Inbox::default();
        let mut first_msg = msg("Discord", "First", 5);
        first_msg.actions = vec![Action {
            key: "reply".into(),
            label: "Reply".into(),
        }];
        let n1 = inbox.receive(0, first_msg, t0);
        let n2 = inbox.receive(0, msg("GitHub", "Second", 5), t0 + Duration::from_secs(1));

        // Begin expiry at deadline: active becomes empty, leaving holds the full stack.
        let t_exp = t0 + Duration::from_secs(6);
        assert!(inbox.begin_expire(t_exp));
        assert!(inbox.active().is_none());
        assert!(inbox.is_leaving());
        assert_eq!(inbox.count(false), 2);
        assert_eq!(inbox.count(true), 0);

        // Hovering while leaving revives the entire stack directly into Expanded view.
        inbox.hover(true, t_exp + Duration::from_millis(120));
        assert!(!inbox.is_leaving());
        assert_eq!(inbox.stage(), Stage::Expanded);
        assert_eq!(inbox.stack_position(), Some((0, 2)));
        assert_eq!(inbox.active().unwrap().id, n2.id);
        assert_eq!(inbox.next_deadline(), None);

        // Step to older notification (2/2), unhover, let it begin leaving again, then click/expand to revive.
        assert!(inbox.select_next(t_exp + Duration::from_millis(200)));
        assert_eq!(inbox.active().unwrap().id, n1.id);
        let t_unhover = t_exp + Duration::from_millis(300);
        inbox.hover(false, t_unhover);
        assert_eq!(inbox.stage(), Stage::Compact);
        let t_exp2 = t_unhover + EXPANDED_LEAVE_DELAY;
        assert!(inbox.begin_expire(t_exp2));
        assert!(inbox.is_leaving());
        assert!(inbox.expand(t_exp2 + Duration::from_millis(100)));
        assert!(!inbox.is_leaving());
        assert_eq!(inbox.stage(), Stage::Expanded);
        // Preserves the selected index and action buttons from before it started leaving.
        assert_eq!(inbox.active().unwrap().id, n1.id);
        assert_eq!(inbox.active().unwrap().message.actions.len(), 1);
        assert_eq!(
            inbox.next_deadline(),
            Some(t_exp2 + Duration::from_millis(100) + EXPANDED_LEAVE_DELAY)
        );

        // Expire again and let exit animation finish without reviving -> archives both and emits Closed.
        let t_exp3 = t_exp2 + Duration::from_millis(100) + EXPANDED_LEAVE_DELAY;
        assert!(inbox.begin_expire(t_exp3));
        let finished = inbox.finish_leaving();
        assert!(!inbox.is_leaving());
        assert_eq!(
            finished.closed,
            vec![(n2.id, CloseReason::Expired), (n1.id, CloseReason::Expired)]
        );
        assert_eq!(inbox.count(true), 2);

        // Client closing a leaving notification removes it so hover cannot revive it.
        let n3 = inbox.receive(0, msg("Mail", "Third", 5), t_exp3 + Duration::from_secs(1));
        assert!(inbox.begin_expire(t_exp3 + Duration::from_secs(6)));
        assert_eq!(
            inbox.close_from_client(n3.id, t_exp3 + Duration::from_secs(6)).closed,
            vec![(n3.id, CloseReason::Requested)]
        );
        assert!(!inbox.is_leaving());
        inbox.hover(true, t_exp3 + Duration::from_secs(6));
        assert!(inbox.active().is_none());
    }

    #[test]
    fn same_sender_notifications_coalesce_under_each_other_without_duplicating_name() {
        let t0 = Instant::now();
        let mut inbox = Inbox::default();
        let make = |app: &str, summary: &str, body: &str| Message {
            app: app.into(),
            summary: summary.into(),
            body: body.into(),
            timeout: Some(Duration::from_secs(5)),
            actions: vec![Action {
                key: "open".into(),
                label: "Open".into(),
            }],
            ..Message::default()
        };

        let m1 = inbox.receive(0, make("Discord", "Mouse", "hey"), t0);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        let m2 = inbox.receive(
            0,
            make("discord", "Mouse", "u there?"),
            t0 + Duration::from_millis(400),
        );
        let m3 = inbox.receive(
            0,
            make("Discord", "Mouse", "join vc"),
            t0 + Duration::from_millis(800),
        );

        // Still a single notification with the sender name shown once and lines stacked underneath.
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        let active = inbox.active().unwrap();
        assert_eq!(active.id, m1.id);
        assert_eq!(active.action_id, m3.id);
        assert_eq!(active.live_ids, vec![m1.id, m2.id, m3.id]);
        assert_eq!(active.message.summary, "Mouse");
        assert_eq!(active.message.body, "hey\nu there?\njoin vc");
        assert_eq!(active.body_segments.len(), 3);
        assert_eq!(
            active
                .body_segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<Vec<_>>(),
            vec!["hey", "u there?", "join vc"]
        );

        // Another notification from a different sender stacks separately, and a follow-up from
        // Mouse promotes Mouse back to `1/2` when not browsing older notifications.
        let gh = inbox.receive(
            0,
            make("GitHub", "CI passed", "All green"),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(inbox.stack_position(), Some((0, 2)));
        assert_eq!(inbox.active().unwrap().id, gh.id);

        let m4 = inbox.receive(
            0,
            make("Discord", "Mouse", "starting now"),
            t0 + Duration::from_millis(1500),
        );
        assert_eq!(inbox.stack_position(), Some((0, 2)));
        assert_eq!(inbox.active().unwrap().id, m1.id);
        assert_eq!(inbox.active().unwrap().body_segments.len(), 4);

        // Dismissing emits NotificationClosed for every coalesced ID and archives the combined body.
        let dismissed = inbox.dismiss();
        assert_eq!(
            dismissed.closed,
            vec![
                (m4.id, CloseReason::Dismissed),
                (m3.id, CloseReason::Dismissed),
                (m2.id, CloseReason::Dismissed),
                (m1.id, CloseReason::Dismissed),
                (gh.id, CloseReason::Dismissed),
            ]
        );
        let history = inbox.history_entries(true, unix_time_ms());
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].summary, "Mouse");
        assert_eq!(history[0].body, "hey\nu there?\njoin vc\nstarting now");

        // Notifications with an empty summary do not coalesce together.
        let e1 = inbox.receive(0, make("System", "", "first"), t0 + Duration::from_secs(3));
        let e2 = inbox.receive(0, make("System", "", "second"), t0 + Duration::from_secs(4));
        assert_ne!(e1.id, e2.id);
        assert_eq!(inbox.stack_position(), Some((0, 2)));
    }

    #[test]
    fn electron_discord_replaces_ids_and_close_patterns_coalesce_without_losing_messages() {
        let t0 = Instant::now();
        let mut inbox = Inbox::default();
        let discord_msg = |body: &str| Message {
            app: "discord".into(),
            summary: "Mouse".into(),
            body: body.into(),
            desktop_entry: Some("discord".into()),
            timeout: Some(Duration::from_secs(5)),
            ..Message::default()
        };

        // 1. Different non-zero replaces_ids (Electron GQuark IDs like 1688 -> 1686).
        let r1 = inbox.receive(1688, discord_msg("first"), t0);
        let r2 = inbox.receive(1686, discord_msg("second"), t0 + Duration::from_millis(300));
        assert_eq!(r1.id, 1688);
        assert_eq!(r2.id, 1686);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.active().unwrap().message.body, "first\nsecond");
        assert_eq!(inbox.active().unwrap().live_ids, vec![1688, 1686]);

        // 2. Same non-zero replaces_id (Electron channel tag reuse).
        let r3 = inbox.receive(1686, discord_msg("third"), t0 + Duration::from_millis(600));
        assert_eq!(r3.id, 1686);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.active().unwrap().message.body, "first\nsecond\nthird");
        assert_eq!(inbox.active().unwrap().body_segments.len(), 3);

        // 3. Client closes the older ID (1688) while 1686 is still live -> card stays open!
        let partial = inbox.close_from_client(1688, t0 + Duration::from_millis(900));
        assert_eq!(partial.closed, vec![(1688, CloseReason::Requested)]);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.active().unwrap().live_ids, vec![1686]);

        // 4. Client closes the last live ID (1686) right before sending the next message (1690):
        //    during `CLIENT_CLOSE_HOLD` the card stays visually intact in `active` (no close
        //    animation, no input-shape drop, no hover loss / twitch!) and appends in place!
        inbox.hover(true, t0 + Duration::from_millis(950));
        assert_eq!(inbox.stage(), Stage::Expanded);
        let t_close = t0 + Duration::from_millis(1000);
        let closed = inbox.close_from_client(1686, t_close);
        assert_eq!(closed.closed, vec![(1686, CloseReason::Requested)]);
        assert!(inbox.active().is_some(), "card stays open during CLIENT_CLOSE_HOLD");
        assert_eq!(inbox.stage(), Stage::Expanded);
        assert_eq!(inbox.next_deadline(), Some(t_close + CLIENT_CLOSE_HOLD));

        let r4 = inbox.receive(1690, discord_msg("fourth"), t0 + Duration::from_millis(1040));
        assert_eq!(r4.id, 1690);
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(inbox.stage(), Stage::Expanded);
        assert_eq!(inbox.active().unwrap().id, 1688);
        assert_eq!(inbox.active().unwrap().pending_close_at, None);
        assert_eq!(
            inbox.active().unwrap().message.body,
            "first\nsecond\nthird\nfourth"
        );
        assert_eq!(inbox.active().unwrap().live_ids, vec![1690]);

        // 5. Genuine close with no follow-up flushes after `CLIENT_CLOSE_HOLD`, and waiting longer
        //    than `CLIENT_CLOSE_COALESCE_WINDOW` starts a fresh notification.
        let t_close2 = t0 + Duration::from_secs(2);
        let _ = inbox.close_from_client(1690, t_close2);
        assert!(inbox.flush_pending_closes(t_close2 + CLIENT_CLOSE_HOLD).0);
        assert!(inbox.active().is_none());
        let r5 = inbox.receive(
            1700,
            discord_msg("fresh later"),
            t_close2
                + CLIENT_CLOSE_HOLD
                + CLIENT_CLOSE_COALESCE_WINDOW
                + Duration::from_millis(50),
        );
        assert_eq!(r5.id, 1700);
        assert_eq!(inbox.active().unwrap().message.body, "fresh later");

        // 6. Synchronous / progress OSD notifications with replaces_id still overwrite in place.
        let _ = inbox.hide_active();
        let make_osd = |body: &str| Message {
            app: "Volume".into(),
            summary: "Speakers".into(),
            body: body.into(),
            synchronous: true,
            timeout: Some(Duration::from_secs(2)),
            ..Message::default()
        };
        let o1 = inbox.receive(42, make_osd("40%"), t0 + Duration::from_secs(10));
        let o2 = inbox.receive(o1.id, make_osd("65%"), t0 + Duration::from_secs(10));
        assert_eq!(o2.id, 42);
        assert_eq!(inbox.active().unwrap().message.body, "65%");
        assert_eq!(inbox.active().unwrap().body_segments.len(), 1);
    }

    #[test]
    fn progress_updates_replace_in_place_and_completion_can_clear_the_bar() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let transfer = |progress, body: &str| Message {
            app: "Files".into(),
            summary: "Backup".into(),
            body: body.into(),
            progress,
            ..Message::default()
        };
        let id = inbox.receive(0, transfer(Some(0), "Preparing files"), now).id;
        inbox.receive(id, transfer(Some(75), "Copying files"), now);
        assert!(inbox.active().is_none());
        assert_eq!(inbox.progress_notice(id).unwrap().message.progress, Some(75));
        assert_eq!(inbox.stack_position(), None);

        // Progress bubbles never expire on their own, no matter how long they sit.
        let much_later = now + Duration::from_secs(6 * 60 * 60);
        assert!(!inbox.begin_expire(much_later));
        assert_eq!(inbox.next_deadline(), None);
        assert_eq!(inbox.progress_notice(id).unwrap().message.progress, Some(75));

        inbox.receive(id, transfer(None, "Backup complete"), much_later);
        let active = inbox.active().unwrap();
        assert_eq!(active.id, id);
        assert_eq!(active.message.progress, None);
        assert_eq!(active.message.body, "Backup complete");
        assert_eq!(active.body_segments.len(), 1);
        assert!(inbox.progress_notice(id).is_none());
        assert_eq!(inbox.stack_position(), Some((0, 1)));
        assert_eq!(
            inbox.next_deadline(),
            Some(much_later + PROGRESS_COMPLETE_TIMEOUT)
        );
    }

    #[test]
    fn progress_bubbles_stay_live_through_synchronous_cancellation_updates() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let base = |progress, resident: bool, body: &str| Message {
            app: "ReCircles".into(),
            summary: "Copying 2 files".into(),
            body: body.into(),
            progress,
            resident,
            synchronous: true,
            ..Message::default()
        };

        // Indeterminate startup ("Scanning…") carries no `value`, only resident + synchronous.
        let id = inbox.receive(0, base(None, true, "Scanning…"), now).id;
        assert!(inbox.active().is_none());
        assert!(inbox.progress_notice(id).is_some());

        // Cancelling drops `resident` and the `value` hint but remains a synchronous update.
        inbox.receive(id, base(None, false, "Cancelling…"), now);
        assert!(inbox.active().is_none());
        assert_eq!(
            inbox.progress_notice(id).unwrap().message.body,
            "Cancelling…"
        );
        assert!(!inbox.begin_expire(now + Duration::from_secs(60)));

        // The final completion notification drops the synchronous hint.
        inbox.receive(
            id,
            Message {
                app: "ReCircles".into(),
                summary: "Cancelled".into(),
                body: String::new(),
                timeout: Some(PROGRESS_COMPLETE_TIMEOUT),
                ..Message::default()
            },
            now + Duration::from_secs(61),
        );
        assert!(inbox.progress_notice(id).is_none());
        assert_eq!(inbox.active().unwrap().message.summary, "Cancelled");
    }

    #[test]
    fn progress_reaching_100_completes_and_then_expires_normally() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let step = |progress| Message {
            app: "Files".into(),
            summary: "Restoring".into(),
            body: format!("{progress}%"),
            progress: Some(progress),
            ..Message::default()
        };

        let id = inbox.receive(0, step(40), now).id;
        assert!(inbox.progress_notice(id).is_some());
        inbox.receive(id, step(99), now + Duration::from_secs(30));
        assert!(inbox.progress_notice(id).is_some());
        assert!(inbox.active().is_none());

        inbox.receive(id, step(100), now + Duration::from_secs(31));
        assert!(inbox.progress_notice(id).is_none());
        assert_eq!(inbox.active().unwrap().message.progress, Some(100));
        assert_eq!(
            inbox.next_deadline(),
            Some(now + Duration::from_secs(31) + PROGRESS_COMPLETE_TIMEOUT)
        );

        assert!(inbox.expire(now + Duration::from_secs(31) + PROGRESS_COMPLETE_TIMEOUT).closed
            .iter()
            .any(|(closed_id, _)| *closed_id == id));
        assert!(inbox.active().is_none());
    }

    #[test]
    fn multiple_progress_notices_keep_separate_bubbles_and_do_not_coalesce() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let op = |app: &str, summary: &str, progress: u8| Message {
            app: app.into(),
            summary: summary.into(),
            body: "Working…".into(),
            progress: Some(progress),
            synchronous: true,
            ..Message::default()
        };

        let first = inbox.receive(0, op("Files", "Copying", 10), now).id;
        let second = inbox.receive(0, op("Files", "Copying", 20), now).id;
        assert_ne!(first, second);
        assert_eq!(inbox.progress_notices().count(), 2);
        assert!(inbox.active().is_none());

        inbox.receive(first, op("Files", "Copying", 30), now);
        assert_eq!(
            inbox.progress_notices().map(|n| n.id).collect::<Vec<_>>(),
            vec![second, first]
        );
        assert!(!inbox.remove_entry(first).0);

        // Same-app progress must never merge into the ordinary burst stack.
        inbox.receive(
            first,
            Message {
                app: "Files".into(),
                summary: "Copied files".into(),
                body: "Done".into(),
                ..Message::default()
            },
            now,
        );
        assert_eq!(inbox.progress_notices().count(), 1);
        assert_eq!(
            inbox.progress_notice(second).unwrap().message.progress,
            Some(20)
        );
        assert_eq!(inbox.active().unwrap().message.summary, "Copied files");
    }

    #[test]
    fn progress_bubbles_survive_hide_dismiss_and_stop_invocation() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let op = Message {
            app: "ReCircles".into(),
            summary: "Copying 2 files".into(),
            body: "73%".into(),
            progress: Some(73),
            synchronous: true,
            resident: true,
            actions: vec![Action {
                key: "stop".into(),
                label: "Stop".into(),
            }],
            ..Message::default()
        };
        let id = inbox.receive(0, op, now).id;
        let revision = inbox.progress_notice(id).unwrap().revision;

        // The Stop action is forwarded without retiring the locked bubble.
        // An update can arrive between GTK button release and idle dispatch.
        inbox.receive(
            id,
            Message {
                progress: Some(74),
                actions: vec![Action {
                    key: "stop".into(),
                    label: "Stop".into(),
                }],
                ..Message::default()
            },
            now,
        );
        let invoked = inbox.invoke(id, revision, "stop").unwrap();
        assert!(!invoked.closes);
        assert!(inbox.progress_notice(id).is_some());

        // Normal stack controls never touch the progress lane.
        let normal = || Message {
            app: "Calendar".into(),
            summary: "Meeting".into(),
            body: "Starts soon".into(),
            ..Message::default()
        };
        inbox.receive(0, normal(), now);
        let _ = inbox.hide_active();
        assert!(inbox.active().is_none());
        assert!(inbox.progress_notice(id).is_some());

        inbox.receive(0, normal(), now);
        let _ = inbox.dismiss();
        assert!(inbox.active().is_none());
        assert!(inbox.progress_notice(id).is_some());
    }

    #[test]
    fn grouped_rich_messages_keep_separate_links_and_plain_history() {
        let mut inbox = Inbox::default();
        let now = Instant::now();
        let message = |uri: &str, label: &str| {
            let (body, rich) = RichBody::parse(format!("<a href=\"{uri}\">{label}</a>"));
            Message {
                app: "Files".into(),
                summary: "Backups".into(),
                body,
                rich_body: rich.map(Rc::new),
                ..Message::default()
            }
        };
        let id = inbox
            .receive(0, message("https://example.com/first", "First"), now)
            .id;
        inbox.receive(id, message("https://example.com/second", "Second"), now);
        let notice = inbox.active().unwrap();
        assert_eq!(notice.body_segments.len(), 2);
        assert_eq!(
            notice.body_segments[0].rich.as_ref().unwrap().links[0].uri,
            "https://example.com/first"
        );
        assert_eq!(
            notice.body_segments[1].rich.as_ref().unwrap().links[0].uri,
            "https://example.com/second"
        );
        assert_eq!(
            inbox.history_entries(false, unix_time_ms())[0].body,
            "First\nSecond"
        );

        inbox.receive(
            id,
            Message {
                app: "Files".into(),
                summary: "Backups".into(),
                body: "Complete".into(),
                synchronous: true,
                ..Message::default()
            },
            now,
        );
        let notice = inbox.active().unwrap();
        assert_eq!(notice.body_segments.len(), 1);
        assert!(notice.body_segments[0].rich.is_none());
    }
}
