//! Application state: one Pi session, its transcript, and the bridge from
//! the RPC client's threads into GPUI's main thread.
//!
//! All blocking work (spawning pi, awaiting responses, scanning sessions)
//! runs on GPUI's background executor; results hop back through
//! `WeakEntity::update`, so the UI never blocks. The event pump subscribes to
//! the client and folds every record into the transcript.

use base64::Engine as _;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ely_gpui_component::git::{DiffLine, LineKind, Stretch, mark_words};
use gpui::{App, AppContext, Context, Entity};
use pi_rpc::client::{ClientEvent, PiClient, PiProcessConfig};
use pi_rpc::protocol::{
    AgentMessage, AssistantMessageEvent, ClearedQueue, Command, Event, Model, Response, RpcRecord,
    SessionEntry, SessionState, SessionStats, StreamingBehavior, ThinkingLevel,
};
use pi_rpc::sessions::{self, SessionGroup};

use crate::i18n;
use crate::voice;

/// Bound for the three initialization requests. A hung Pi must not leave the
/// window "connecting" for minutes.
const INIT_TIMEOUT: Duration = Duration::from_secs(20);

/// How the connection to pi stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conn {
    /// No session yet; the welcome screen owns the window.
    Idle,
    /// A pi process is being spawned and initialized.
    Connecting,
    /// A live session.
    Live,
    /// pi died on its own; pido is relaunching it for the same session.
    /// `attempt` is the number of the spawn that is next.
    Reconnecting { attempt: u32 },
    /// The connection died; `String` explains why.
    Dead(String),
}

/// What a crash recovery needs to relaunch pi for the same session.
#[derive(Clone)]
struct Recovery {
    cwd: PathBuf,
    session: Option<String>,
    args: Vec<String>,
    attempt: u32,
}

/// Seconds to wait before each recovery spawn; the last entry repeats.
const RECOVERY_DELAYS: [u64; 8] = [1, 2, 4, 8, 15, 30, 30, 30];

/// The pi build pido expects. Older CLIs lack protocol surface pido speaks
/// every day (the `get_entries` leaf cursor, session sync events), so a
/// lower version earns a soft banner — degraded, not broken: unknown
/// records are skipped, not fatal.
pub const MIN_PI_VERSION: (u64, u64, u64) = (1, 0, 0);

/// Environment probe results for the welcome screen.
#[derive(Debug, Clone, Default)]
pub struct Environment {
    /// `Some(version)` when the pi CLI was found.
    pub pi_version: Option<String>,
    /// Why a `pi` that exists cannot run (a missing `node`, a bad binary).
    /// `None` when it is absent or healthy — those two cases have their own
    /// banner text.
    pub pi_error: Option<String>,
    /// Provider names that answer `pi auth check` with ready.
    pub ready_providers: Vec<String>,
    /// pi's resolved `retry.enabled`, read from its settings files during
    /// the probe; `get_state` does not carry it.
    pub auto_retry: bool,
    /// Whether the probed pi is the app's bundled one, for the welcome
    /// banner's source label.
    pub pi_bundled: bool,
}

/// A line in the transcript.
#[derive(Debug, Clone)]
pub enum TranscriptItem {
    User {
        text: gpui::SharedString,
        /// Wall-clock stamp, unix seconds; drives the hover footer.
        time: Option<i64>,
        images: Vec<UserImage>,
    },
    /// A turn's status line, sitting between its prompt and its content.
    /// `took` None means the turn is still running (the clock ticks).
    Turn {
        started: Instant,
        took: Option<Duration>,
    },
    Assistant(Box<AssistantView>),
    Tool(ToolView),
    /// A direct shell command (`bash` RPC): its output streamed in while
    /// `running`; the id keys aborts and streamed deltas.
    Shell {
        id: String,
        command: String,
        output: String,
        running: bool,
    },
    Notice {
        kind: NoticeKind,
        text: String,
    },
}

/// Pi's message timestamps are unix **milliseconds** as f64; older builds
/// may send seconds. Returns seconds, or None for zero/absent stamps.
fn unix_secs(timestamp: f64) -> Option<i64> {
    if timestamp <= 0.0 {
        return None;
    }
    let secs = if timestamp >= 1e11 {
        // Milliseconds: a date after ~5138 CE cannot be a sane seconds value.
        (timestamp / 1000.0) as i64
    } else {
        timestamp as i64
    };
    (secs > 0).then_some(secs)
}

/// Tokens used by one assistant message, from its usage report.
fn message_tokens(usage: Option<&pi_rpc::protocol::Usage>) -> Option<u64> {
    let usage = usage?;
    Some(
        usage
            .total_tokens
            .unwrap_or(usage.input + usage.output + usage.cache_read + usage.cache_write),
    )
}

/// Now, as unix seconds.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct AssistantView {
    /// Text blocks keyed by their streaming `contentIndex`. A message can hold
    /// several blocks around tool calls; a single buffer would let `text_end`
    /// overwrite earlier text mid-stream.
    pub text_blocks: BTreeMap<u32, String>,
    pub thinking_blocks: BTreeMap<u32, String>,
    pub live_text: Option<u32>,
    pub live_thinking: Option<u32>,
    pub finished: bool,
    pub started: Instant,
    pub took: Option<Duration>,
    /// Provider error text for a failed assistant message, when any.
    pub error: Option<String>,
    /// pi's cumulative token count for the streaming message, from
    /// `message_update`; cleared when the finished message carries its own.
    pub live_tokens: Option<u64>,
    /// Wall-clock stamp of the finished message, unix seconds.
    pub time: Option<i64>,
    /// Tokens the message's turn reported, from its usage.
    pub tokens: Option<u64>,
    /// Finished messages keep their joined text and parsed blocks, so a
    /// repaint does not re-join strings or re-parse Markdown.
    /// Filled the first time a finished message is drawn: parsing at load
    /// time would stall opening a long session on messages nobody looks at.
    geometry_cache: std::cell::RefCell<Option<CachedMarkdown>>,
    thinking_cache: std::cell::RefCell<Option<gpui::SharedString>>,
}

impl std::fmt::Debug for AssistantView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssistantView")
            .field("blocks", &self.text_blocks.len())
            .field("finished", &self.finished)
            .field("live", &self.live_text.is_some())
            .finish()
    }
}

impl AssistantView {
    fn streaming() -> Self {
        Self {
            text_blocks: BTreeMap::new(),
            thinking_blocks: BTreeMap::new(),
            live_text: None,
            live_thinking: None,
            finished: false,
            started: Instant::now(),
            took: None,
            error: None,
            live_tokens: None,
            time: None,
            tokens: None,
            geometry_cache: std::cell::RefCell::new(None),
            thinking_cache: std::cell::RefCell::new(None),
        }
    }

    fn from_message(message: &pi_rpc::protocol::AssistantMessage) -> Self {
        let mut view = Self::streaming();
        for (index, block) in message.content.iter().enumerate() {
            let index = index as u32;
            match block {
                pi_rpc::protocol::AssistantContent::Text { text } => {
                    view.text_blocks.insert(index, text.clone());
                }
                pi_rpc::protocol::AssistantContent::Thinking { thinking } => {
                    view.thinking_blocks.insert(index, thinking.clone());
                }
                pi_rpc::protocol::AssistantContent::ToolCall(_)
                | pi_rpc::protocol::AssistantContent::Unknown => {}
            }
        }
        view.finished = true;
        view.error = message.error_message.clone();
        view.time = unix_secs(message.timestamp);
        view.tokens = message_tokens(message.usage.as_ref());
        view
    }

    /// Rendered text, keeping blocks separated so two blocks never merge.
    pub fn text(&self) -> gpui::SharedString {
        let cached = self.geometry_cache.borrow().clone();
        match cached {
            Some(cached) => cached.text,
            None => join_blocks(&self.text_blocks).into(),
        }
    }

    /// The message's text and parsed blocks, computed on first use and kept.
    ///
    /// `None` while the message is still streaming: those redraw from the
    /// source, which is unavoidable for live text.
    pub fn cached(&self) -> Option<CachedMarkdown> {
        if !self.finished || self.live_text.is_some() {
            return None;
        }
        let mut cache = self.geometry_cache.borrow_mut();
        if cache.is_none() {
            let text: gpui::SharedString = join_blocks(&self.text_blocks).into();
            *cache = Some(CachedMarkdown {
                blocks: parse_markdown(&text),
                text,
            });
        }
        cache.clone()
    }

    /// Whether any text block has content; cheaper than `text()` for folded
    /// rows, which never render and so never fill the text cache.
    pub fn has_text(&self) -> bool {
        self.text_blocks.values().any(|text| !text.is_empty())
    }

    pub fn thinking(&self) -> gpui::SharedString {
        let cached = self.thinking_cache.borrow().clone();
        match cached {
            Some(text) => text,
            None => {
                let text: gpui::SharedString = join_blocks(&self.thinking_blocks).into();
                *self.thinking_cache.borrow_mut() = Some(text.clone());
                text
            }
        }
    }
}

/// Fold `cwd` if it is open, unfold it if it is folded.
pub fn toggle_fold(collapsed: &mut std::collections::HashSet<String>, cwd: &str) {
    if !collapsed.remove(cwd) {
        collapsed.insert(cwd.to_string());
    }
}

/// Raw pi flags from `PIDO_EXTRA_ARGS` (e.g. `-e ./my-ext.ts`), for trying
/// extensions without a settings UI.
pub fn extra_args() -> Vec<String> {
    std::env::var("PIDO_EXTRA_ARGS")
        .map(|args| args.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// One row of the sidebar: a project header or a session.
#[derive(Debug, Clone)]
pub enum SidebarRow {
    /// A project directory: its short label, its full path (for the fold and
    /// for starting a session there) and whether it is folded. The archive
    /// fold has an empty `cwd` and its label comes from the locale.
    Group {
        label: gpui::SharedString,
        cwd: gpui::SharedString,
        folded: bool,
        sessions: usize,
        archived: bool,
    },
    /// A session file.
    Session {
        path: gpui::SharedString,
        session_id: gpui::SharedString,
        title: gpui::SharedString,
        /// Last activity, unix seconds: the age label is built at draw time,
        /// so it follows the locale without rebuilding the rows.
        updated: Option<i64>,
        pinned: bool,
        archived: bool,
        /// How many fork generations sit above this one; drives the indent.
        depth: usize,
        /// Direct forks this session has, for the fold arrow.
        children: usize,
        /// While searching: a snippet from the session's content that
        /// matched, when the title itself did not.
        hint: Option<gpui::SharedString>,
    },
}

/// A session path as the pin and archive sets compare it.
pub fn session_key(path: &str) -> String {
    let mut key = path.replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') {
        key.pop();
    }
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// Show a session's file in the platform's file manager, with the file
/// itself picked where the platform supports it.
pub fn reveal_in_folder(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// One session as a sidebar row.
fn session_row(
    session: &sessions::SessionSummary,
    pinned: bool,
    archived: bool,
    depth: usize,
    children: usize,
    hint: Option<String>,
) -> SidebarRow {
    let title = session
        .name
        .clone()
        .or_else(|| session.preview.clone())
        .unwrap_or_else(|| session.session_id.clone());
    SidebarRow::Session {
        path: session.path.to_string_lossy().into_owned().into(),
        session_id: session.session_id.clone().into(),
        title: title.into(),
        updated: session.updated_secs,
        pinned,
        archived,
        depth,
        children,
        hint: hint.map(gpui::SharedString::from),
    }
}

/// Order one project's sessions as a fork tree: each session nests under the
/// file its header's `parentSession` names (pi writes it on every fork and
/// clone), pinned sessions hoist to roots, and sessions whose parent is not
/// in the tree (deleted, archived, or another project's file) stand as roots.
/// `collapsed` hides a session's subtree. Cycles — impossible in practice,
/// but a copied file could make one — still list, emitted as roots.
fn session_tree<'a>(
    sessions: &[&'a sessions::SessionSummary],
    pinned: &HashSet<String>,
    collapsed: &HashSet<String>,
) -> Vec<(usize, &'a sessions::SessionSummary)> {
    fn emit<'a>(
        session: &'a sessions::SessionSummary,
        depth: usize,
        children: &HashMap<String, Vec<&'a sessions::SessionSummary>>,
        collapsed: &HashSet<String>,
        emitted: &mut HashSet<String>,
        rows: &mut Vec<(usize, &'a sessions::SessionSummary)>,
    ) {
        let key = session_key(&session.path.to_string_lossy());
        if !emitted.insert(key.clone()) {
            return;
        }
        rows.push((depth, session));
        if collapsed.contains(&key) {
            return;
        }
        for kid in children.get(&key).into_iter().flatten() {
            emit(kid, depth + 1, children, collapsed, emitted, rows);
        }
    }

    fn mark(
        session: &sessions::SessionSummary,
        children: &HashMap<String, Vec<&sessions::SessionSummary>>,
        reachable: &mut HashSet<String>,
    ) {
        let key = session_key(&session.path.to_string_lossy());
        if !reachable.insert(key.clone()) {
            return;
        }
        for kid in children.get(&key).into_iter().flatten() {
            mark(kid, children, reachable);
        }
    }

    let key = |session: &sessions::SessionSummary| session_key(&session.path.to_string_lossy());
    let listed: HashSet<String> = sessions.iter().map(|s| key(s)).collect();
    let mut children: HashMap<String, Vec<&sessions::SessionSummary>> = HashMap::new();
    let mut roots: Vec<&sessions::SessionSummary> = Vec::new();
    for session in sessions {
        match &session.parent_session {
            Some(parent)
                if !pinned.contains(&key(session)) && listed.contains(&session_key(parent)) =>
            {
                children
                    .entry(session_key(parent))
                    .or_default()
                    .push(session);
            }
            _ => roots.push(session),
        }
    }
    // The scanner lists newest first; pinned hoisted roots lead.
    let (hoisted, plain): (Vec<_>, Vec<_>) = roots
        .into_iter()
        .partition(|session| pinned.contains(&key(session)));
    let ordered_roots: Vec<&sessions::SessionSummary> = hoisted.into_iter().chain(plain).collect();
    // Everything reachable from a root belongs to the tree — folded subtrees
    // included — so the cycle rescue below cannot hoist them as orphans.
    let mut reachable = HashSet::new();
    for root in &ordered_roots {
        mark(root, &children, &mut reachable);
    }
    let mut rows = Vec::with_capacity(sessions.len());
    let mut emitted = HashSet::new();
    for root in &ordered_roots {
        emit(root, 0, &children, collapsed, &mut emitted, &mut rows);
    }
    // A cycle never reaches a root; its members still list, as roots.
    for session in sessions {
        if !reachable.contains(&key(session)) {
            emit(session, 0, &children, collapsed, &mut emitted, &mut rows);
        }
    }
    rows
}

/// Flatten grouped sessions into the sidebar's row order: pinned sessions
/// first inside their project, forks nested under the session they were
/// forked from, archived ones collected into a fold at the bottom. The
/// archive fold sits under the empty-string key. `hints` carries the
/// content-search snippets shown under matched rows while searching.
fn flatten_groups(
    groups: &[SessionGroup],
    collapsed: &std::collections::HashSet<String>,
    labels: &HashMap<String, String>,
    pinned: &HashSet<String>,
    archived: &HashSet<String>,
    collapsed_sessions: &HashSet<String>,
    hints: &HashMap<String, String>,
) -> Vec<SidebarRow> {
    let mut rows = Vec::with_capacity(
        groups
            .iter()
            .map(|group| group.sessions.len() + 1)
            .sum::<usize>(),
    );
    let mut archived_sessions: Vec<&sessions::SessionSummary> = Vec::new();
    for group in groups {
        let is_archived = |session: &sessions::SessionSummary| {
            archived.contains(&session_key(&session.path.to_string_lossy()))
        };
        // The user's label wins over the folder's tail.
        let label = labels
            .get(&session_key(&group.cwd))
            .cloned()
            .unwrap_or_else(|| shorten_project(&group.cwd));
        let active: Vec<&sessions::SessionSummary> = group
            .sessions
            .iter()
            .filter(|session| !is_archived(session))
            .collect();
        archived_sessions.extend(group.sessions.iter().filter(|session| is_archived(session)));
        let folded = collapsed.contains(&group.cwd);
        rows.push(SidebarRow::Group {
            label: label.into(),
            cwd: group.cwd.clone().into(),
            folded,
            sessions: active.len(),
            archived: false,
        });
        if folded {
            continue;
        }
        // Forks nest under the session they were forked from; pinned ones
        // hoist to roots and lead, the rest keep the scanner's order.
        for (depth, session) in session_tree(&active, pinned, collapsed_sessions) {
            let pinned = pinned.contains(&session_key(&session.path.to_string_lossy()));
            let children = active
                .iter()
                .filter(|other| {
                    other.parent_session.as_deref().is_some_and(|parent| {
                        session_key(parent) == session_key(&session.path.to_string_lossy())
                    })
                })
                .count();
            let hint = hints
                .get(&session_key(&session.path.to_string_lossy()))
                .cloned();
            rows.push(session_row(session, pinned, false, depth, children, hint));
        }
    }
    if !archived_sessions.is_empty() {
        archived_sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_secs));
        let folded = collapsed.contains("");
        rows.push(SidebarRow::Group {
            label: "".into(),
            cwd: "".into(),
            folded,
            sessions: archived_sessions.len(),
            archived: true,
        });
        if !folded {
            for session in archived_sessions {
                let hint = hints
                    .get(&session_key(&session.path.to_string_lossy()))
                    .cloned();
                rows.push(session_row(
                    session,
                    pinned.contains(&session_key(&session.path.to_string_lossy())),
                    true,
                    0,
                    0,
                    hint,
                ));
            }
        }
    }
    rows
}

/// Retitle the sidebar row that points at `file`, if the list holds it. Lets
/// a rename show immediately instead of waiting for the next disk scan.
fn patch_session_title(rows: &mut [SidebarRow], file: &str, name: &str) {
    for row in rows {
        if let SidebarRow::Session { path, title, .. } = row
            && path.as_ref() == file
        {
            *title = name.to_string().into();
        }
    }
}

/// `/` separators throughout, so display and keys agree everywhere.
fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// A unified patch's file path and its hunks, for the diff viewer. None when
/// the patch holds no hunks.
fn parse_patch(patch: &str) -> Option<(String, Vec<Stretch>)> {
    let (mut old_path, mut new_path) = (None, None);
    let mut hunks = Vec::new();
    let mut lines = patch.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix("--- ") {
            old_path = patch_path(rest);
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            new_path = patch_path(rest);
        } else if line.starts_with("@@") {
            let (mut old_no, mut new_no) = hunk_starts(line)?;
            let mut body: Vec<DiffLine> = Vec::new();
            while let Some(next) = lines.peek() {
                let next: &str = next;
                // The next hunk, the next file, or the patch's end.
                if next.starts_with("@@") || next.starts_with("--- ") || next.starts_with("+++ ") {
                    break;
                }
                let next = lines.next().unwrap_or_default();
                if next.is_empty() {
                    break;
                }
                let (kind, text) = match next.as_bytes()[0] {
                    b' ' => (LineKind::Same, &next[1..]),
                    b'-' => (LineKind::Removed, &next[1..]),
                    b'+' => (LineKind::Added, &next[1..]),
                    // "\ No newline at end of file" and anything else.
                    _ => continue,
                };
                let (old, new) = match kind {
                    LineKind::Same => {
                        old_no += 1;
                        new_no += 1;
                        (Some(old_no - 1), Some(new_no - 1))
                    }
                    LineKind::Removed => {
                        old_no += 1;
                        (Some(old_no - 1), None)
                    }
                    LineKind::Added => {
                        new_no += 1;
                        (None, Some(new_no - 1))
                    }
                };
                body.push(DiffLine {
                    kind,
                    old,
                    new,
                    text: text.trim_end_matches('\r').to_string().into(),
                    words: Vec::new(),
                });
            }
            if !body.is_empty() {
                mark_words(&mut body);
                hunks.push(Stretch::Hunk {
                    header: line.to_string().into(),
                    lines: body,
                });
            }
        }
    }
    if hunks.is_empty() {
        return None;
    }
    let path = match (old_path, new_path) {
        // Git-style patches prefix the two sides with `a/` and `b/`; Pi's own
        // patches carry the same path on both sides.
        (Some(old), Some(new)) => match (old.strip_prefix("a/"), new.strip_prefix("b/")) {
            (Some(old), Some(new)) if old == new => new.to_string(),
            _ => new,
        },
        (_, Some(new)) => new,
        (Some(old), None) => old,
        (None, None) => return None,
    };
    Some((path, hunks))
}

/// The path a patch header line names, without its timestamp.
fn patch_path(raw: &str) -> Option<String> {
    let raw = raw.split('\t').next().unwrap_or(raw).trim();
    (!raw.is_empty() && raw != "/dev/null").then(|| raw.to_string())
}

/// The old and new start lines of a `@@ -a,b +c,d @@` header.
fn hunk_starts(header: &str) -> Option<(usize, usize)> {
    let rest = header.strip_prefix("@@")?;
    let spec = &rest[..rest.find("@@")?];
    let mut parts = spec.split_whitespace();
    let start = |side: &str| {
        side.split(',')
            .next()
            .and_then(|line| line.parse::<usize>().ok())
    };
    Some((
        start(parts.next()?.strip_prefix('-')?)?,
        start(parts.next()?.strip_prefix('+')?)?,
    ))
}

/// A `write` call's path and content, when its arguments carry both.
fn write_args(args: Option<&serde_json::Value>) -> Option<(String, String)> {
    let args = args?;
    let path = args.get("path")?.as_str()?;
    let content = args.get("content")?.as_str()?;
    Some((path.to_string(), content.to_string()))
}

/// A whole file as added lines: what a `write` shows, since its old text is
/// gone by the time the result arrives.
fn added_stretches(content: &str) -> Vec<Stretch> {
    let lines: Vec<DiffLine> = content
        .lines()
        .enumerate()
        .map(|(ix, text)| DiffLine {
            kind: LineKind::Added,
            old: None,
            new: Some(ix + 1),
            text: text.trim_end_matches('\r').to_string().into(),
            words: Vec::new(),
        })
        .collect();
    if lines.is_empty() {
        return Vec::new();
    }
    vec![Stretch::Hunk {
        header: format!("@@ -0,0 +1,{} @@", lines.len()).into(),
        lines,
    }]
}

/// Lines added and removed across hunks.
fn stretches_stat(stretches: &[Stretch]) -> (usize, usize) {
    stretches
        .iter()
        .flat_map(|stretch| match stretch {
            Stretch::Hunk { lines, .. } | Stretch::Folded(lines) => lines.as_slice(),
        })
        .fold((0, 0), |(added, removed), line| match line.kind {
            LineKind::Added => (added + 1, removed),
            LineKind::Removed => (added, removed + 1),
            LineKind::Same => (added, removed),
        })
}

/// `D:\develop\code\pido` → `code / pido`, so a project header stays short.
/// The dialog messages reuse it under a display-oriented alias.
pub fn shorten_project_display(path: &str) -> String {
    shorten_project(path)
}
pub fn shorten_project(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|p| !p.is_empty()).collect();
    match parts.len() {
        0 => path.to_string(),
        1 => parts[0].to_string(),
        n => format!("{} / {}", parts[n - 2], parts[n - 1]),
    }
}

/// A finished message's text and its parsed blocks.
#[derive(Clone)]
pub struct CachedMarkdown {
    pub text: gpui::SharedString,
    pub blocks: std::rc::Rc<[ely_gpui_component::documents::MarkdownBlock]>,
}

/// Parse Markdown once into the blocks the renderer draws.
pub fn parse_markdown(source: &str) -> std::rc::Rc<[ely_gpui_component::documents::MarkdownBlock]> {
    use ely_gpui_component::documents::{MarkdownReader, markdown_tree, mdast};
    let root = markdown_tree(source);
    let reader = MarkdownReader::joined(source, &root);
    let mut blocks = Vec::new();
    if let mdast::Node::Root(parent) = &root {
        for child in &parent.children {
            reader.block(child, &mut blocks);
        }
    }
    std::rc::Rc::from(blocks.as_slice())
}

fn join_blocks(blocks: &BTreeMap<u32, String>) -> String {
    blocks
        .values()
        .filter(|text| !text.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// An image on its way to gpui's content-addressed cache.
///
/// The payload stays in the shape it arrived in (arc'd bytes, or the base64
/// text pi sends) and is decoded the first time it is painted: opening a
/// session with fifty screenshots must not decode all of them up front, and
/// cloning a transcript row must not copy megabytes.
#[derive(Clone, Debug)]
pub struct StoredImage {
    /// Taken when the image is decoded: once gpui owns its copy, holding the
    /// payload too would double the image's footprint.
    source: std::cell::RefCell<Option<ImageSource>>,
    format: gpui::ImageFormat,
    decoded: std::cell::OnceCell<Option<Arc<gpui::Image>>>,
}

#[derive(Clone, Debug)]
enum ImageSource {
    /// Encoded bytes we already hold, e.g. a file just read from disk.
    Bytes(Arc<Vec<u8>>),
    /// base64 exactly as pi's protocol carries it.
    Base64(Arc<str>),
}

impl StoredImage {
    /// An image whose encoded bytes are already in memory.
    fn from_bytes(bytes: Arc<Vec<u8>>, mime: &str) -> Self {
        Self {
            source: std::cell::RefCell::new(Some(ImageSource::Bytes(bytes))),
            format: image_format(mime),
            decoded: std::cell::OnceCell::new(),
        }
    }

    /// An image pi sent as base64; decoded on first paint.
    fn from_base64(data: &str, mime: &str) -> Self {
        Self {
            source: std::cell::RefCell::new(Some(ImageSource::Base64(Arc::from(data)))),
            format: image_format(mime),
            decoded: std::cell::OnceCell::new(),
        }
    }

    /// The decoded image, or `None` when the payload cannot be decoded (a
    /// malformed base64 string, most often). Decoding happens once; a failure
    /// is remembered so a broken image is not retried every frame.
    pub fn image(&self) -> Option<&Arc<gpui::Image>> {
        self.decoded
            .get_or_init(|| {
                let bytes = match self.source.borrow_mut().take()? {
                    ImageSource::Bytes(bytes) => (*bytes).clone(),
                    ImageSource::Base64(data) => base64::engine::general_purpose::STANDARD
                        .decode(data.as_ref())
                        .ok()?,
                };
                Some(Arc::new(gpui::Image {
                    format: self.format,
                    id: image_id(&bytes),
                    bytes,
                }))
            })
            .as_ref()
    }
}

/// An image attached to a user prompt, with the name it was staged under.
#[derive(Clone, Debug)]
pub struct UserImage {
    pub name: String,
    pub stored: StoredImage,
}

impl UserImage {
    /// The decoded image, or `None` when the payload cannot be decoded.
    pub fn image(&self) -> Option<&Arc<gpui::Image>> {
        self.stored.image()
    }
}

#[derive(Debug, Clone)]
pub struct ToolView {
    pub call_id: String,
    pub name: String,
    /// Pretty-printed arguments, when known.
    pub args: Option<gpui::SharedString>,
    pub running: bool,
    pub failed: bool,
    pub result: Option<gpui::SharedString>,
    /// Images the tool returned, decoded once and keyed by content hash.
    pub images: Vec<StoredImage>,
    pub started: Instant,
    pub took: Option<Duration>,
}

/// One file the agent changed in this session, with every edit to it parsed
/// for the diff viewer.
#[derive(Clone)]
pub struct ChangeFile {
    /// Normalized identity: the absolute path with `/` separators, lowercased
    /// on Windows, so relative and absolute reports of one file group up.
    pub key: String,
    /// Shown to the user: relative to the project when it lives inside it.
    pub path: gpui::SharedString,
    pub added: usize,
    pub removed: usize,
    /// Its edits, oldest first, as hunks the diff viewer draws.
    pub stretches: std::rc::Rc<Vec<Stretch>>,
    /// Sequence number of the last edit; files list newest first.
    touched: u64,
}

/// Arguments of a `write` call seen at start, waiting for its result.
struct PendingWrite {
    path: String,
    content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Warn,
    Error,
}

/// One banner. `id` keeps a click bound to the row it saw even if another
/// notice arrives first; `key` lets transient status lines (retrying,
/// compacting) replace themselves.
#[derive(Debug, Clone)]
pub struct Notice {
    pub id: u64,
    pub key: String,
    pub kind: NoticeKind,
    pub text: String,
}

/// How a message typed while the agent runs is delivered: steer into the
/// current run, or queue behind it as a follow-up. Pure client preference —
/// pi takes whichever command each message carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueChoice {
    #[default]
    Steer,
    FollowUp,
}

impl QueueChoice {
    fn key(self) -> &'static str {
        match self {
            QueueChoice::Steer => "steer",
            QueueChoice::FollowUp => "follow_up",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "steer" => Some(QueueChoice::Steer),
            "follow_up" => Some(QueueChoice::FollowUp),
            _ => None,
        }
    }
}

/// The command palette's entry categories; the view maps these to icons and
/// localized labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteKind {
    Command,
    Model,
    Thinking,
    Session,
    Action,
    File,
}

/// What running a palette entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    SwitchSession(PathBuf),
    SetModel {
        provider: String,
        model_id: String,
    },
    SetThinking(ThinkingLevel),
    RunCommand(String),
    /// Insert a `!` prefix into the composer; typing after it runs the
    /// rest as a shell command.
    ShellTemplate,
    /// Look for a newer release and report the outcome.
    CheckUpdate,
    /// Insert a workspace file reference at the composer caret.
    InsertFile(String),
    NewChat,
    ExportHtml,
    Compact,
    ToggleTheme,
}

/// One command-palette entry, as plain data so the list stays testable. The
/// view supplies icons and the category's localized label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub kind: PaletteKind,
    /// A stable row value; the picker keys rows by it.
    pub value: String,
    pub label: String,
    pub action: PaletteAction,
}

pub struct AppState {
    pub conn: Conn,
    pub environment: Environment,
    pub cwd: Option<PathBuf>,
    pub transcript: Vec<TranscriptItem>,
    /// True between `agent_start` and `agent_settled`.
    pub streaming: bool,
    pub models: Vec<Model>,
    pub current_model: Option<Model>,
    pub thinking_levels: Vec<ThinkingLevel>,
    pub thinking_level: Option<ThinkingLevel>,
    /// Sessions per project, as last scanned. The sidebar draws
    /// `sidebar_rows`, which is this flattened once per scan.
    pub session_groups: Vec<SessionGroup>,
    /// Projects the user folded shut, keyed by working directory. The
    /// archive fold uses the empty string.
    pub collapsed_projects: std::collections::HashSet<String>,
    /// Sessions whose fork subtree the user folded shut, keyed like the
    /// pin/archive sets. Not persisted: forks refold on restart.
    pub collapsed_sessions: std::collections::HashSet<String>,
    /// Project folders the user added; they list even without sessions.
    pub user_projects: Vec<String>,
    /// Sidebar labels the user gave projects, keyed like pin/archive sets.
    pub project_labels: HashMap<String, String>,
    /// How pi delivers queued steers/follow-ups: all at once, or one per
    /// turn. Two independent switches, defaults reported by pi.
    pub steer_mode: Option<pi_rpc::protocol::QueueMode>,
    pub follow_up_mode: Option<pi_rpc::protocol::QueueMode>,
    /// The sidebar's session search: the trimmed query (empty when off) and
    /// a generation that retires stale background content searches.
    search_query: String,
    search_gen: u64,
    /// Content-search hits: session file path → the snippet that matched.
    content_hits: Vec<(String, String)>,
    /// Why the client last died, for the give-up banner.
    last_error: String,
    /// Bumped on every successful connect; the liveness probe loop of an
    /// older client stops when it sees a different generation.
    conn_gen: u64,
    /// Consecutive failed liveness probes; two in a row declare pi wedged.
    probe_fail: u32,
    /// Active crash recovery: what to relaunch and how many times already.
    recovering: Option<Recovery>,
    /// Sessions the user pinned, as normalized keys.
    pub pinned_sessions: HashSet<String>,
    /// Sessions the user archived, as normalized keys.
    pub archived_sessions: HashSet<String>,
    /// The sidebar's rows, flattened once per scan: a header per project and
    /// a row per session. Rendering reads these instead of rebuilding strings
    /// per frame, and the list virtualises over the same order.
    pub sidebar_rows: Vec<SidebarRow>,
    pub session_name: Option<String>,
    /// The active session's file path, as reported by `get_state`.
    pub session_file: Option<String>,
    /// The active session's id, as reported by `get_state`.
    pub session_id: Option<String>,
    /// The session `new_chat` just started. Pi assigns the file path in
    /// `new_session` but only writes the file with the first assistant
    /// reply, so until a scan finds it the sidebar draws a draft row for it
    /// instead of dropping the new session from the list.
    draft_session_file: Option<String>,
    /// Set by `new_chat` until `get_state` reports the new session's file.
    awaiting_new_session_file: bool,
    /// Set while a startup resume is in flight: once live, load its history.
    last_session_loaded: bool,
    pub stats: Option<SessionStats>,
    /// Pi's auto-compaction switch, as `get_state` last reported it. `None`
    /// before the first round trip.
    pub auto_compaction: Option<bool>,
    /// Pi's auto-retry switch, read from pi's settings files at probe time
    /// (`get_state` does not carry it) and toggled optimistically.
    pub auto_retry: Option<bool>,
    /// Set between `auto_retry_start` and its end event, while pi waits out
    /// a backoff to retry the run.
    pub retrying: bool,
    /// Dismissible banners over the transcript, oldest first. A queue keeps
    /// retry/compaction/error notices from silently replacing each other.
    pub notices: VecDeque<Notice>,
    /// Monotonic notice id for stable dismiss targets.
    next_notice_id: u64,
    /// The last-used project directory, to prefill the welcome picker.
    pub last_project: Option<String>,
    /// Counter for staging image keys.
    next_image_key: u64,
    /// Counter for direct shell command ids.
    next_shell_id: u64,
    /// Extension commands, prompt templates and skills pi offers at `/`.
    pub commands: Vec<pi_rpc::protocol::CommandInfo>,
    /// Workspace files offered at `@`, as project-relative paths.
    pub workspace_files: Vec<String>,
    /// Images staged for the next prompt/steer (paste, picker or drop).
    pub pending_images: Vec<PendingImage>,
    /// An extension dialog waiting for the user (select/confirm/input/
    /// editor). None while nothing asks.
    pub pending_dialog: Option<pi_rpc::protocol::ExtensionUiRequest>,
    /// Bumped whenever the conversation is replaced, so the message list gets
    /// a fresh scroll/away state instead of reusing the old session's.
    pub session_epoch: u64,
    /// The open session's branch tree, fetched on demand for the right
    /// panel's tree tab. `None` until asked, and after the session was
    /// replaced — the tab refetches when it opens.
    pub session_tree: Option<Vec<TreeRow>>,
    /// Bumped when a session action (connect/new/switch/fork/disconnect)
    /// starts; its async callbacks compare this and drop stale results.
    session_gen: u64,
    /// Steer messages queued by the UI that pi has not delivered yet.
    pending_steers: Vec<String>,
    /// Follow-up messages queued by the UI that pi has not delivered yet.
    pending_follow_ups: Vec<String>,
    /// Where a message typed mid-run goes: steer the current run or queue
    /// as a follow-up. The composer shows the toggle while streaming.
    pub queue_mode: QueueChoice,
    /// Messages waiting in pi's queues, as `queue_update` reports them.
    pub queued_steers: Vec<gpui::SharedString>,
    pub queued_follow_ups: Vec<gpui::SharedString>,
    /// Turn status lines the user re-opened after completion, keyed by the
    /// turn item's transcript index.
    pub expanded_turns: std::collections::HashSet<u64>,
    /// Where the assistant view currently receiving deltas lives. Cached so
    /// every delta does not scan the whole transcript backwards.
    open_view_ix: Option<usize>,
    /// True between a prompt and its `agent_settled`; drives the one-second
    /// ticker that keeps the working clock moving during silent stretches.
    turn_running: bool,
    /// Files the agent changed in this session, newest first.
    pub changes: Vec<ChangeFile>,
    /// Counter stamped on each recorded change.
    changes_seq: u64,
    /// `write` calls whose arguments arrived but whose result has not.
    pending_writes: HashMap<String, PendingWrite>,
    /// Text Esc or a failed send wants put back into the composer. The root
    /// view drains this into the draft field.
    pub pending_composer_text: Option<String>,
    /// Transcribed speech waiting for this slot's composer. Drained like
    /// `pending_composer_text`, but inserted at the caret with a space
    /// rather than a newline: dictation appends to what is already typed.
    pub pending_voice_text: Option<String>,
    /// Cached session scan keyed by file metadata.
    session_scan: Arc<Mutex<sessions::SessionScanner>>,
    client: Option<PiClient>,
}

impl AppState {
    /// `session_scan` is shared across the app's session slots, so their
    /// background scans reuse one incremental cache instead of each slot
    /// re-reading every file.
    pub fn new(
        cx: &mut App,
        session_scan: std::sync::Arc<std::sync::Mutex<sessions::SessionScanner>>,
    ) -> Entity<Self> {
        let persisted = crate::settings::Settings::load();
        let last_project = persisted.last_project;
        let queue_mode = persisted
            .queue_mode
            .as_deref()
            .and_then(QueueChoice::from_key)
            .unwrap_or_default();
        let user_projects = persisted.projects.clone();
        let pinned_sessions = persisted
            .pinned_sessions
            .iter()
            .map(|path| session_key(path))
            .collect();
        let archived_sessions = persisted
            .archived_sessions
            .iter()
            .map(|path| session_key(path))
            .collect();
        cx.new(|cx| {
            // The archive fold starts shut; it only lists when something is in it.
            let mut collapsed = HashSet::new();
            collapsed.insert(String::new());
            let state = Self {
                conn: Conn::Idle,
                environment: Environment::default(),
                cwd: None,
                transcript: Vec::new(),
                streaming: false,
                models: Vec::new(),
                current_model: None,
                thinking_levels: Vec::new(),
                thinking_level: None,
                session_groups: Vec::new(),
                sidebar_rows: Vec::new(),
                collapsed_projects: collapsed,
                collapsed_sessions: HashSet::new(),
                user_projects,
                project_labels: persisted.project_labels.iter().cloned().collect(),
                pinned_sessions,
                archived_sessions,
                session_name: None,
                session_file: None,
                last_error: String::new(),
                conn_gen: 0,
                probe_fail: 0,
                recovering: None,
                session_id: None,
                draft_session_file: None,
                awaiting_new_session_file: false,
                last_session_loaded: false,
                stats: None,
                auto_compaction: None,
                auto_retry: None,
                retrying: false,
                notices: VecDeque::new(),
                next_notice_id: 1,
                last_project,
                next_image_key: 1,
                next_shell_id: 1,
                commands: Vec::new(),
                workspace_files: Vec::new(),
                pending_images: Vec::new(),
                pending_dialog: None,
                session_epoch: 0,
                session_tree: None,
                session_gen: 0,
                pending_steers: Vec::new(),
                pending_follow_ups: Vec::new(),
                queue_mode,
                queued_steers: Vec::new(),
                queued_follow_ups: Vec::new(),
                expanded_turns: std::collections::HashSet::new(),
                open_view_ix: None,
                turn_running: false,
                changes: Vec::new(),
                changes_seq: 0,
                pending_writes: HashMap::new(),
                pending_composer_text: None,
                pending_voice_text: None,
                search_query: String::new(),
                steer_mode: None,
                follow_up_mode: None,
                search_gen: 0,
                content_hits: Vec::new(),
                session_scan,
                client: None,
            };
            state.probe_environment(cx);
            state
        })
    }

    fn client(&self) -> Option<PiClient> {
        self.client.clone()
    }

    /// Take text a cancelled/failed action wants restored to the composer.
    pub fn take_pending_composer_text(&mut self) -> Option<String> {
        self.pending_composer_text.take()
    }

    /// Take text dictation produced for this slot's composer.
    pub fn take_pending_voice_text(&mut self) -> Option<String> {
        self.pending_voice_text.take()
    }

    // -- voice ---------------------------------------------------------------

    /// The voice pipeline's status, for the composer's mic and the settings
    /// row. The pipeline is global (one microphone, one model), so this is
    /// a snapshot of the shared runtime, not of this session's state.
    pub fn voice_status(&self) -> voice::VoiceStatus {
        voice::status()
    }

    /// The mic button: fetch the model first when it is missing, then
    /// start or stop dictation. States that are busy (downloading,
    /// transcribing) or failed ignore the click — the button reads
    /// disabled there; this is just the defensive path.
    pub fn voice_mic_clicked(&mut self, cx: &mut Context<Self>) {
        match voice::status() {
            voice::VoiceStatus::NoModel => self.start_voice_download(cx),
            voice::VoiceStatus::Idle => self.start_recording(cx),
            voice::VoiceStatus::Recording { .. } => self.stop_and_transcribe(cx),
            voice::VoiceStatus::Downloading { .. }
            | voice::VoiceStatus::ModelFailed { .. }
            | voice::VoiceStatus::Transcribing => {}
        }
    }

    /// Fetch the SenseVoice model in the background, mirroring the update
    /// banner's plumbing: the blocking download writes atomics, a ticker
    /// folds them into the runtime status every 250 ms. A failure lands in
    /// `ModelFailed` — dictation stays unavailable until a retry succeeds,
    /// which is what offline use looks like: no model, no mic.
    pub fn start_voice_download(&mut self, cx: &mut Context<Self>) {
        {
            let mut runtime = voice::lock();
            if matches!(runtime.status, voice::VoiceStatus::Downloading { .. }) {
                return;
            }
            runtime.status = voice::VoiceStatus::Downloading {
                received: 0,
                total: 0,
            };
        }
        cx.notify();
        use std::sync::atomic::{AtomicU64, Ordering};
        let received = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let ticker_received = received.clone();
        let ticker_total = total.clone();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let finished = this
                    .update(cx, |_, cx| {
                        let mut runtime = voice::lock();
                        if let voice::VoiceStatus::Downloading {
                            received: r,
                            total: t,
                        } = &mut runtime.status
                        {
                            *r = ticker_received.load(Ordering::Relaxed);
                            *t = ticker_total.load(Ordering::Relaxed);
                            cx.notify();
                            false
                        } else {
                            true
                        }
                    })
                    .unwrap_or(true);
                if finished {
                    break;
                }
            }
        })
        .detach();
        let download_received = received.clone();
        let download_total = total.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    voice::download_model(move |received, total| {
                        download_received.store(received, Ordering::Relaxed);
                        download_total.store(total, Ordering::Relaxed);
                    })
                })
                .await;
            let failure = match result {
                Ok(()) if voice::model_ready() => None,
                Ok(()) => Some("the model files are missing after download".to_string()),
                Err(error) => Some(format!("{error:#}")),
            };
            this.update(cx, |s, cx| {
                let mut runtime = voice::lock();
                runtime.status = match &failure {
                    Some(message) => voice::VoiceStatus::ModelFailed {
                        message: message.clone(),
                    },
                    None => voice::VoiceStatus::Idle,
                };
                drop(runtime);
                if let Some(message) = failure {
                    s.push_notice(
                        NoticeKind::Error,
                        format!("{}: {message}", i18n::t(cx, "voice_model_failed")),
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Open the microphone; failures (no device, a wedged driver) become a
    /// notice and dictation stays available for the next click. A watchdog
    /// ticker feeds the waveform and stops the capture at the record cap.
    /// Opening the device takes tens of milliseconds — done inline so the
    /// mic flips to its recording state in the same frame it succeeds.
    pub fn start_recording(&mut self, cx: &mut Context<Self>) {
        let handle = match voice::start_recording() {
            Ok(handle) => handle,
            Err(error) => {
                self.push_notice(
                    NoticeKind::Warn,
                    format!("{}: {error}", i18n::t(cx, "voice_record_failed")),
                );
                cx.notify();
                return;
            }
        };
        let since = handle.started_at();
        {
            let mut runtime = voice::lock();
            runtime.set_recorder(handle);
            runtime.status = voice::VoiceStatus::Recording { since };
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let timed_out = voice::lock()
                    .recording_elapsed()
                    .is_some_and(|elapsed| elapsed >= voice::max_record());
                if timed_out {
                    this.update(cx, |s, cx| s.stop_and_transcribe(cx)).ok();
                    break;
                }
                let recording = matches!(voice::status(), voice::VoiceStatus::Recording { .. });
                this.update(cx, |_, cx| cx.notify()).ok();
                if !recording {
                    break;
                }
            }
        })
        .detach();
    }

    /// Finish dictation: stop the capture, decode its samples off the UI
    /// thread, and hand the text to this slot's composer through
    /// `pending_voice_text`. Too-short captures (a click, not speech) go
    /// back to idle without a decoder round trip.
    pub fn stop_and_transcribe(&mut self, cx: &mut Context<Self>) {
        {
            let mut runtime = voice::lock();
            if !matches!(runtime.status, voice::VoiceStatus::Recording { .. }) {
                return;
            }
            runtime.status = voice::VoiceStatus::Transcribing;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let decoded = cx
                .background_executor()
                .spawn(async move {
                    let recorder = voice::lock().take_recorder();
                    let Some(recorder) = recorder else {
                        return Ok(String::new());
                    };
                    let rate = recorder.sample_rate();
                    let elapsed = recorder.elapsed();
                    let samples = recorder.stop()?;
                    if elapsed < Duration::from_millis(300) || samples.is_empty() {
                        return Ok(String::new());
                    }
                    let transcriber = voice::Transcriber::shared()?;
                    transcriber
                        .lock()
                        .expect("voice lock")
                        .transcribe(rate, &samples)
                })
                .await;
            this.update(cx, |s, cx| {
                {
                    let mut runtime = voice::lock();
                    runtime.status = voice::VoiceStatus::Idle;
                }
                match decoded {
                    Ok(text) if !text.trim().is_empty() => s.pending_voice_text = Some(text),
                    Ok(_) => {}
                    Err(error) => s.push_notice(
                        NoticeKind::Warn,
                        format!("{}: {error}", i18n::t(cx, "voice_transcribe_failed")),
                    ),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Drop the recording without transcribing it.
    pub fn voice_cancel(&mut self, cx: &mut Context<Self>) {
        let mut runtime = voice::lock();
        runtime.drop_recorder();
        runtime.status = voice::VoiceStatus::Idle;
        drop(runtime);
        cx.notify();
    }

    // -- environment --------------------------------------------------------

    /// Probe the pi CLI and provider auth in the background for the welcome
    /// screen. Only providers present in `auth.json` (plus the common ones
    /// for env-var auth) are checked, in parallel so startup is not serialized
    /// behind several Node processes.
    ///
    /// The result is stored process-wide: every session slot would otherwise
    /// re-run the `pi --version` + `pi auth check` fleet. Slots are created
    /// seconds apart by user action, so a first-caller-wins race here is
    /// harmless — the loser re-probes and overwrites with fresher data.
    fn probe_environment(&self, cx: &Context<Self>) {
        if let Ok(cached) = Self::shared_environment().lock()
            && let Some(env) = cached.clone()
        {
            let auto_retry = env.auto_retry;
            cx.spawn(async move |this, cx| {
                this.update(cx, |s, cx| {
                    s.auto_retry = Some(auto_retry);
                    s.environment = env;
                    cx.notify();
                })
                .ok();
            })
            .detach();
            return;
        }
        let cwd = self.cwd.clone();
        let pi_selection = crate::settings::Settings::load().pi_source().to_rpc();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    let probe = pi_rpc::client::probe_pi_install(None, &pi_selection);
                    let pi_bundled = probe
                        .command()
                        .map(|command| command.is_bundled())
                        .unwrap_or(false);
                    let Some(pi_version) = probe.version().map(str::to_string) else {
                        // Missing or broken: keep the difference so the banner
                        // can say which, and hand over the failure text.
                        return Environment {
                            pi_version: None,
                            pi_error: probe.problem(),
                            ready_providers: Vec::new(),
                            auto_retry: true,
                            pi_bundled,
                        };
                    };
                    let retry_enabled = pi_rpc::client::pi_retry_enabled(cwd.as_deref());
                    let ready_providers = probe_ready_providers_blocking(&pi_selection);
                    Environment {
                        pi_version: Some(pi_version),
                        pi_error: None,
                        ready_providers,
                        auto_retry: retry_enabled,
                        pi_bundled,
                    }
                })
                .await;
            if let Ok(mut cached) = Self::shared_environment().lock() {
                *cached = Some(found.clone());
            }
            this.update(cx, |s, cx| {
                s.auto_retry = Some(found.auto_retry);
                s.environment = found;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The process-wide environment probe store; see `probe_environment`.
    pub(crate) fn shared_environment() -> &'static std::sync::Mutex<Option<Environment>> {
        static CELL: std::sync::OnceLock<std::sync::Mutex<Option<Environment>>> =
            std::sync::OnceLock::new();
        CELL.get_or_init(|| std::sync::Mutex::new(None))
    }

    /// Forget the cached probe, so the next slot re-probes — used when the
    /// pi choice changes in settings and the stored probe no longer matches
    /// what a new connection would spawn.
    pub(crate) fn clear_shared_environment() {
        if let Ok(mut cached) = Self::shared_environment().lock() {
            *cached = None;
        }
    }

    // -- session lifecycle --------------------------------------------------

    /// Spawn pi in `cwd` and initialize the session. When `resume_session`
    /// names an existing session file it is loaded into pi at startup and its
    /// transcript is restored, so the app reopens where the user left off.
    pub fn connect(
        &mut self,
        cwd: PathBuf,
        resume_session: Option<String>,
        extra_args: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if !cwd.is_dir() {
            self.push_notice(NoticeKind::Error, i18n::t(cx, "dir_invalid").to_string());
            cx.notify();
            return;
        }
        // A recovery spawn keeps the frozen transcript on screen, keeps the
        // Reconnecting state, and leaves the recovery bookkeeping alone; a
        // fresh connect wipes everything and cancels any recovery in flight.
        self.session_gen += 1;
        let session_gen = self.session_gen;
        let recovery = self.recovering.clone();
        // Replacing a live pi: shut the old one down deliberately. The
        // generation bump below makes its remaining events (including the
        // Disconnected) die at the pump.
        if recovery.is_none()
            && let Some(old) = self.client.take()
        {
            old.shutdown();
        }
        self.conn_gen += 1;
        if recovery.is_none() {
            self.conn = Conn::Connecting;
            self.transcript.clear();
            self.expanded_turns.clear();
            self.open_view_ix = None;
            self.turn_running = false;
            self.clear_changes();
            self.notices.clear();
            self.retrying = false;
            self.session_epoch += 1;
            self.session_tree = None;
            self.pending_steers.clear();
            self.pending_follow_ups.clear();
            self.queued_steers.clear();
            self.queued_follow_ups.clear();
            self.pending_composer_text = None;
            self.last_project = Some(cwd.to_string_lossy().into_owned());
            crate::settings::save_setting(|s| {
                s.last_project = self.last_project.clone();
            });
        }
        self.cwd = Some(cwd.clone());
        self.streaming = false;
        self.stats = None;
        self.session_name = None;
        cx.notify();

        // A stale session file must not break the spawn; fall back to fresh.
        let mut args: Vec<String> = Vec::new();
        self.last_session_loaded = false;
        self.session_file = None;
        if let Some(session) = resume_session
            && std::path::Path::new(&session).is_file()
        {
            log::info!("state: resuming session {session}");
            args.push("--session".into());
            args.push(session.clone());
            self.session_file = Some(session);
            self.last_session_loaded = true;
        }
        args.extend(extra_args);
        // The pi choice is read per connection, so a settings change reaches
        // the next session without a restart.
        let pi_selection = crate::settings::Settings::load().pi_source().to_rpc();
        let config = PiProcessConfig::new(&cwd)
            .with_args(args)
            .with_pi_selection(pi_selection);
        log::info!("state: connecting in {}", config.cwd.display());
        cx.spawn(async move |this, cx| {
            let spawned = cx
                .background_executor()
                .spawn(async move { PiClient::spawn(&config) })
                .await;
            match spawned {
                Ok(client) => {
                    log::info!("state: pi spawned, running init requests");
                    // Run the three independent round trips in parallel, each
                    // with a short timeout — off the foreground executor, so a
                    // wedged pi cannot freeze the window.
                    let init_client = client.clone();
                    let (state_result, models_result, levels_result) = cx
                        .background_executor()
                        .spawn(async move {
                            std::thread::scope(|scope| {
                                let state_client = init_client.clone();
                                let models_client = init_client.clone();
                                let levels_client = init_client.clone();
                                let state = scope.spawn(move || {
                                    state_client
                                        .request_with_timeout(Command::GetState, INIT_TIMEOUT)
                                });
                                let models = scope.spawn(move || {
                                    models_client.request_with_timeout(
                                        Command::GetAvailableModels,
                                        INIT_TIMEOUT,
                                    )
                                });
                                let levels = scope.spawn(move || {
                                    levels_client.request_with_timeout(
                                        Command::GetAvailableThinkingLevels,
                                        INIT_TIMEOUT,
                                    )
                                });
                                (
                                    state.join().unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!("get_state panicked"))
                                    }),
                                    models.join().unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!("get_available_models panicked"))
                                    }),
                                    levels.join().unwrap_or_else(|_| {
                                        Err(anyhow::anyhow!(
                                            "get_available_thinking_levels panicked"
                                        ))
                                    }),
                                )
                            })
                        })
                        .await;
                    log::info!(
                        "state: init done, get_state ok={}",
                        state_result.as_ref().map(|r| r.success).unwrap_or(false)
                    );
                    this.update(cx, |s, cx| {
                        if s.session_gen != session_gen {
                            // Another connect/session action superseded this
                            // one; the new client is dropped at the end of
                            // this task and shuts itself down.
                            return;
                        }
                        let failed = state_result.as_ref().err().map(|e| e.to_string());
                        log::info!("state: applying connect result, failed={failed:?}");
                        s.client = Some(client.clone());
                        match failed {
                            Some(error) => {
                                if recovery.is_some() {
                                    s.schedule_reconnect(cx);
                                } else {
                                    let stderr = client.last_stderr();
                                    s.conn = Conn::Dead(if stderr.is_empty() {
                                        error
                                    } else {
                                        format!("{error}\n{stderr}")
                                    });
                                }
                            }
                            None => {
                                s.conn = Conn::Live;
                                s.recovering = None;
                                s.notices.clear();
                                s.retrying = false;
                                if let Ok(Ok(Some(payload))) =
                                    state_result.map(|r| r.data_as::<SessionState>())
                                {
                                    s.current_model = payload.model;
                                    s.thinking_level = payload.thinking_level;
                                    s.session_name = payload.session_name;
                                    s.session_id = payload.session_id;
                                    s.streaming = payload.is_streaming;
                                    s.auto_compaction = Some(payload.auto_compaction_enabled);
                                    s.steer_mode = payload.steering_mode;
                                    s.follow_up_mode = payload.follow_up_mode;
                                    s.remember_session_file(payload.session_file.as_deref());
                                }
                                // A fresh pi process owns no draft session;
                                // the previous one died with its file.
                                s.draft_session_file = None;
                                s.awaiting_new_session_file = false;
                                if let Ok(Ok(Some(payload))) = models_result
                                    .map(|r| r.data_as::<pi_rpc::protocol::AvailableModels>())
                                {
                                    s.models = payload.models;
                                }
                                if let Ok(Ok(Some(payload))) = levels_result.map(|r| {
                                    r.data_as::<pi_rpc::protocol::AvailableThinkingLevels>()
                                }) {
                                    s.thinking_levels = payload.levels;
                                    s.thinking_levels
                                        .retain(|level| *level != ThinkingLevel::Unknown);
                                }
                                s.conn_gen += 1;
                                let generation = s.conn_gen;
                                s.start_pump(generation, client.clone(), cx);
                                s.probe_fail = 0;
                                s.start_probe_loop(s.conn_gen, cx);
                                // A resumed session opens with its history;
                                // a fresh one starts empty.
                                if s.last_session_loaded {
                                    s.last_session_loaded = false;
                                    s.load_history(cx);
                                }
                                s.load_commands(cx);
                                s.scan_workspace_files(cx);
                                s.refresh_stats(cx);
                            }
                        }
                        s.refresh_sessions(cx);
                        cx.notify();
                    })
                    .ok();
                }
                Err(error) => {
                    this.update(cx, |s, cx| {
                        if s.session_gen != session_gen {
                            return;
                        }
                        if recovery.is_some() {
                            s.schedule_reconnect(cx);
                        } else {
                            s.conn = Conn::Dead(error.to_string());
                        }
                        cx.notify();
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    /// A liveness probe every 45s while a session is live: GetState must
    /// come back within 15s, or some other record must have arrived since
    /// the probe started. Two dead probes in a row mean the process is
    /// wedged — kill it and let the recovery loop relaunch pi for the same
    /// session. The loop dies with its generation, so each reconnect owns
    /// exactly one probe.
    fn start_probe_loop(&self, generation: u64, cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(45))
                    .await;
                let probe = this.update(cx, |s, _| {
                    if s.conn_gen != generation || s.conn != Conn::Live {
                        return None;
                    }
                    s.client.clone()
                });
                let Ok(Some(probe_client)) = probe else {
                    break;
                };
                let seen = probe_client.records_seen();
                let moved = probe_client.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        moved.request_with_timeout(
                            Command::GetState,
                            std::time::Duration::from_secs(15),
                        )
                    })
                    .await;
                let alive = this.update(cx, |s, cx| {
                    if s.conn_gen != generation || s.conn != Conn::Live {
                        return false;
                    }
                    let answered = result.as_ref().map(|r| r.success).unwrap_or(false);
                    let busy = probe_client.records_seen() > seen;
                    if answered || busy {
                        s.probe_fail = 0;
                    } else {
                        s.probe_fail += 1;
                    }
                    if s.probe_fail >= 2 {
                        log::warn!(
                            "state: pi unresponsive ({} probes), killing for recovery",
                            s.probe_fail
                        );
                        s.probe_fail = 0;
                        if let Some(client) = s.client.take() {
                            client.kill();
                        }
                        // The reader surfaces the disconnect; the existing
                        // recovery loop relaunches pi for the same session.
                    }
                    cx.notify();
                    s.conn == Conn::Live
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Wait out the backoff for the next recovery spawn, then retry. Bails
    /// when the attempt is stale (the user did something else) or when the
    /// attempts ran out, falling back to the welcome screen with the reason.
    fn schedule_reconnect(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.recovering.clone() else {
            return;
        };
        let attempt = info.attempt;
        if attempt as usize >= RECOVERY_DELAYS.len() {
            let reason = std::mem::take(&mut self.last_error);
            self.conn = if reason.is_empty() {
                Conn::Dead("pi kept dying".to_string())
            } else {
                Conn::Dead(reason)
            };
            self.recovering = None;
            self.notices.clear();
            self.retrying = false;
            cx.notify();
            return;
        }
        let delay = RECOVERY_DELAYS[(attempt as usize).min(RECOVERY_DELAYS.len() - 1)];
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(delay))
                .await;
            this.update(cx, |s, cx| {
                let Some(info) = s.recovering.clone() else {
                    return;
                };
                if info.attempt != attempt {
                    return; // a newer attempt or a fresh connect superseded it
                }
                s.conn = Conn::Reconnecting {
                    attempt: attempt + 1,
                };
                if let Some(info) = s.recovering.as_mut() {
                    info.attempt = attempt + 1;
                }
                let notice = i18n::t_arg(cx, "reconnecting", "n", &(attempt + 1).to_string());
                s.push_notice(NoticeKind::Warn, notice.to_string());
                cx.notify();
                let Recovery {
                    cwd, session, args, ..
                } = info;
                s.connect(cwd, session, args, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Persist the active session file so the next launch resumes it.
    ///
    /// Pi reports a session path as soon as a session exists, but only creates
    /// the file on the first message. Persist just paths that are on disk; an
    /// empty session must not become a resume target that fails the file
    /// existence check at startup.
    fn remember_session_file(&mut self, session_file: Option<&str>) {
        self.session_file = session_file.map(str::to_string);
        let persisted = session_file.filter(|path| std::path::Path::new(path).is_file());
        crate::settings::save_setting(|s| {
            s.last_session = persisted.map(str::to_string);
        });
    }

    /// The sidebar's rows from the last scan and the current pin/archive sets.
    /// The unsaved session `new_chat` just opened is merged in as a draft so
    /// it shows before pi writes its file.
    fn sidebar_rows_now(&self) -> Vec<SidebarRow> {
        // While searching, matches surface wherever they live: projects
        // unfold, the archive fold opens, and sessions that only matched by
        // content carry their snippet as a hint.
        let searching = !self.search_query.is_empty();
        let needle = self.search_query.to_lowercase();
        let title_hit = |session: &sessions::SessionSummary| {
            let haystacks = [
                session.name.as_deref(),
                session.preview.as_deref(),
                Some(session.session_id.as_str()),
            ];
            haystacks
                .into_iter()
                .flatten()
                .any(|text| fuzzy_matches(text, &needle))
        };
        let hint_for = |session: &sessions::SessionSummary| -> Option<String> {
            let key = session_key(&session.path.to_string_lossy());
            self.content_hits
                .iter()
                .find(|(path, _)| session_key(path) == key)
                .map(|(_, snippet)| snippet.clone())
        };

        let mut groups = self.session_groups.clone();
        if let Some(draft) = self.draft_summary() {
            // New activity leads its project, and that project leads the
            // list; the scanner orders things the same way once the file
            // exists.
            let project = session_key(&draft.cwd);
            let keep = !searching || title_hit(&draft);
            match groups
                .iter()
                .position(|group| session_key(&group.cwd) == project)
            {
                Some(ix) => {
                    let mut group = groups.remove(ix);
                    if keep {
                        group.sessions.insert(0, draft);
                    }
                    groups.insert(0, group);
                }
                None => {
                    if keep {
                        groups.insert(
                            0,
                            SessionGroup {
                                cwd: draft.cwd.clone(),
                                sessions: vec![draft],
                            },
                        );
                    }
                }
            }
        }
        if searching {
            for group in &mut groups {
                group
                    .sessions
                    .retain(|session| title_hit(session) || hint_for(session).is_some());
            }
            groups.retain(|group| !group.sessions.is_empty());
        }
        let (collapsed_projects, collapsed_sessions) = if searching {
            (Default::default(), Default::default())
        } else {
            (
                self.collapsed_projects.clone(),
                self.collapsed_sessions.clone(),
            )
        };
        let hints: HashMap<String, String> = if searching {
            self.content_hits
                .iter()
                .map(|(path, snippet)| (session_key(path), snippet.clone()))
                .collect()
        } else {
            Default::default()
        };
        flatten_groups(
            &groups,
            &collapsed_projects,
            &self.project_labels,
            &self.pinned_sessions,
            &self.archived_sessions,
            &collapsed_sessions,
            &hints,
        )
    }

    /// The transcript indices that render right now: folded tool rows and
    /// folded content-less assistant rows stay out of the list entirely, so
    /// hidden content keeps no slot. List rows address this order.
    pub fn visible_rows(&self) -> Vec<usize> {
        self.transcript
            .iter()
            .enumerate()
            .filter(|(ix, item)| match item {
                TranscriptItem::Tool(_) => {
                    !turn_folded_for(&self.transcript, *ix, &self.expanded_turns)
                }
                TranscriptItem::Assistant(view) => {
                    !(turn_folded_for(&self.transcript, *ix, &self.expanded_turns)
                        && !view.has_text()
                        && view.error.is_none())
                }
                _ => true,
            })
            .map(|(ix, _)| ix)
            .collect()
    }

    /// The palette's entries for `query`, in pick order: pi commands, models,
    /// thinking levels, sessions, then app actions — lowercase substring
    /// filter, capped. The four app actions carry their labels from the
    /// caller (they are localized there).
    pub fn palette_items(
        &self,
        query: &str,
        files: &[String],
        actions: &[(String, PaletteAction)],
    ) -> Vec<PaletteItem> {
        const CAP: usize = 15;
        let needle = query.trim().to_lowercase();
        let mut items: Vec<PaletteItem> = Vec::new();
        let fits = |len: usize, label: &str| len < CAP && fuzzy_matches(label, &needle);
        // Filter first, then cap: a file past the first eight must still be
        // findable through the palette.
        for file in files {
            if fits(items.len(), file) {
                items.push(PaletteItem {
                    kind: PaletteKind::File,
                    value: format!("file:{file}"),
                    label: file.clone(),
                    action: PaletteAction::InsertFile(file.clone()),
                });
            }
        }
        for command in &self.commands {
            let label = format!("/{}", command.name);
            if fits(items.len(), &label) {
                items.push(PaletteItem {
                    kind: PaletteKind::Command,
                    value: format!("command:{}", command.name),
                    label,
                    action: PaletteAction::RunCommand(format!("/{}", command.name)),
                });
            }
        }
        for model in &self.models {
            if fits(items.len(), &model.name) {
                items.push(PaletteItem {
                    kind: PaletteKind::Model,
                    value: format!("model:{}", model.id),
                    label: model.name.clone(),
                    action: PaletteAction::SetModel {
                        provider: model.provider.clone().unwrap_or_default(),
                        model_id: model.id.clone(),
                    },
                });
            }
        }
        for &level in &self.thinking_levels {
            let label = level_slug(level).to_string();
            if fits(items.len(), &label) {
                items.push(PaletteItem {
                    kind: PaletteKind::Thinking,
                    value: format!("thinking:{label}"),
                    label,
                    action: PaletteAction::SetThinking(level),
                });
            }
        }
        for group in &self.session_groups {
            for session in &group.sessions {
                let label = session
                    .name
                    .clone()
                    .or_else(|| session.preview.clone())
                    .unwrap_or_else(|| session.session_id.clone());
                if fits(items.len(), &label) {
                    items.push(PaletteItem {
                        kind: PaletteKind::Session,
                        value: format!("session:{}", session.session_id),
                        label,
                        action: PaletteAction::SwitchSession(session.path.clone()),
                    });
                }
            }
        }
        for (label, action) in actions {
            if fits(items.len(), label) {
                items.push(PaletteItem {
                    kind: PaletteKind::Action,
                    value: format!("action:{label}"),
                    label: label.clone(),
                    action: action.clone(),
                });
            }
        }
        items
    }

    /// Set the sidebar's session search. Title matches apply immediately;
    /// content matches run in the background after a short debounce, and a
    /// newer query retires the stale results via the generation.
    pub fn set_search(&mut self, query: &str, cx: &mut Context<Self>) {
        let query = query.trim().to_string();
        if self.search_query == query {
            return;
        }
        self.search_query = query.clone();
        self.search_gen += 1;
        let stamp = self.search_gen;
        self.sidebar_rows = self.sidebar_rows_now();
        if query.is_empty() {
            self.content_hits.clear();
            cx.notify();
            return;
        }
        let dir = sessions::default_session_dir();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let hits = cx
                .background_executor()
                .spawn(async move {
                    match dir {
                        Some(dir) => sessions::search_content(&dir, &query),
                        None => Vec::new(),
                    }
                })
                .await;
            this.update(cx, |s, cx| {
                if s.search_gen != stamp {
                    return; // a newer query superseded this one
                }
                s.content_hits = hits
                    .into_iter()
                    .map(|(path, snippet)| (path.to_string_lossy().into_owned(), snippet))
                    .collect();
                s.sidebar_rows = s.sidebar_rows_now();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The draft row for the session `new_chat` just opened: pi already knows
    /// the file path but has not written the file, so a scan cannot list it.
    /// None once the scan holds that path.
    fn draft_summary(&self) -> Option<sessions::SessionSummary> {
        let path = self.draft_session_file.as_deref()?;
        let cwd = self.cwd.as_ref()?.to_string_lossy().into_owned();
        let key = session_key(path);
        let listed = self.session_groups.iter().any(|group| {
            group
                .sessions
                .iter()
                .any(|session| session_key(&session.path.to_string_lossy()) == key)
        });
        if listed {
            return None;
        }
        Some(sessions::SessionSummary {
            path: PathBuf::from(path),
            session_id: self.session_id.clone().unwrap_or_default(),
            cwd,
            timestamp: None,
            updated_secs: Some(now_secs()),
            name: self.session_name.clone(),
            preview: None,
            message_count: 0,
            parent_session: None,
        })
    }

    /// Whether `path` is the unsaved session `new_chat` just opened: its row
    /// keeps a draft title until pi writes the file.
    /// Whether a run is in flight — streaming deltas or a working turn.
    /// The shell's sidebar status marks read this per slot.
    pub fn is_running(&self) -> bool {
        self.streaming || self.turn_running
    }

    /// Re-read the settings-backed sidebar data (pins, archives, projects,
    /// labels) and rebuild the rows. Called when a slot becomes active:
    /// another slot may have changed them while this one slept, and the
    /// shared scanner cache makes the follow-up scan cheap.
    pub fn sync_sidebar(&mut self, cx: &mut Context<Self>) {
        let persisted = crate::settings::Settings::load();
        self.user_projects = persisted.projects.clone();
        self.project_labels = persisted.project_labels.iter().cloned().collect();
        self.pinned_sessions = persisted
            .pinned_sessions
            .iter()
            .map(|path| session_key(path))
            .collect();
        self.archived_sessions = persisted
            .archived_sessions
            .iter()
            .map(|path| session_key(path))
            .collect();
        self.sidebar_rows = self.sidebar_rows_now();
        self.refresh_sessions(cx);
    }
    pub fn is_draft_session(&self, path: &str) -> bool {
        self.draft_session_file
            .as_deref()
            .is_some_and(|draft| session_key(draft) == session_key(path))
    }

    /// One clock per second while a turn runs, so the working time advances
    /// even when the model is quietly thinking and no deltas arrive.
    fn spawn_turn_ticker(&self, cx: &Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let awake = this.update(cx, |s, cx| {
                    if s.turn_running {
                        cx.notify();
                        true
                    } else {
                        false
                    }
                });
                if !awake.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Freeze the running turn's clock; a no-op when nothing is running.
    fn finish_running_turn(&mut self) {
        self.turn_running = false;
        for item in self.transcript.iter_mut().rev() {
            if let TranscriptItem::Turn { started, took } = item {
                if took.is_none() {
                    *took = Some(started.elapsed());
                }
                break;
            }
        }
    }

    /// Fold or unfold a project in the sidebar. An empty `cwd` folds the
    /// archive list.
    pub fn toggle_project(&mut self, cwd: &str, cx: &mut Context<Self>) {
        toggle_fold(&mut self.collapsed_projects, cwd);
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Add a project folder to the sidebar. It keeps its place across
    /// restarts and shows even before it has any sessions; the folder's own
    /// name is its label, as `shorten_project` renders it.
    pub fn add_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let cwd = match path.canonicalize() {
            Ok(cwd) => cwd.to_string_lossy().into_owned(),
            Err(error) => {
                self.push_notice(
                    NoticeKind::Error,
                    i18n::t_arg(cx, "add_project_failed", "e", &error.to_string()).to_string(),
                );
                cx.notify();
                return;
            }
        };
        let known = self.user_projects.iter().any(|project| project == &cwd)
            || self.session_groups.iter().any(|group| group.cwd == cwd);
        if !known {
            self.user_projects.push(cwd.clone());
            crate::settings::save_setting(|s| s.projects = self.user_projects.clone());
        }
        // The scan merges it in; if it is already there the list just unfolds
        // to it.
        self.collapsed_projects.remove(&cwd);
        self.refresh_sessions(cx);
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Drop a project from the sidebar: forget the user-added entry, and
    /// fold bookkeeping for it. The sessions stay on disk; only the added
    /// project row goes away.
    pub fn remove_project(&mut self, cwd: &str, cx: &mut Context<Self>) {
        self.user_projects
            .retain(|project| session_key(project) != session_key(cwd));
        crate::settings::save_setting(|s| s.projects = self.user_projects.clone());
        self.collapsed_projects.remove(cwd);
        self.refresh_sessions(cx);
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Rename a project's sidebar label. Projects take their name from the
    /// folder, so this is an alias: stored per project, shown instead of the
    /// folder's tail.
    pub fn rename_project(&mut self, cwd: &str, name: &str, cx: &mut Context<Self>) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        self.project_labels.insert(session_key(cwd), name.clone());
        let labels: Vec<(String, String)> = self
            .project_labels
            .iter()
            .map(|(key, label)| (key.clone(), label.clone()))
            .collect();
        crate::settings::save_setting(|s| s.project_labels = labels);
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Fold or unfold every project group at once (the header's chevron).
    pub fn set_all_projects_folded(&mut self, folded: bool, cx: &mut Context<Self>) {
        self.collapsed_projects.clear();
        if folded {
            for group in &self.session_groups {
                if group.cwd.is_empty() {
                    continue; // the archive fold keeps its own state
                }
                self.collapsed_projects.insert(group.cwd.clone());
            }
            self.collapsed_projects.insert(String::new());
        }
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Whether every project group is currently folded (drives the header's
    /// chevron).
    pub fn all_projects_folded(&self) -> bool {
        self.session_groups
            .iter()
            .all(|group| group.cwd.is_empty() || self.collapsed_projects.contains(&group.cwd))
    }

    /// Pin or unpin a session; pinned sessions lead their project group.
    pub fn toggle_pin(&mut self, path: &str, cx: &mut Context<Self>) {
        let key = session_key(path);
        if !self.pinned_sessions.remove(&key) {
            self.pinned_sessions.insert(key);
        }
        let mut pinned: Vec<String> = self.pinned_sessions.iter().cloned().collect();
        pinned.sort();
        crate::settings::save_setting(|s| s.pinned_sessions = pinned);
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Fold or unfold a session's fork subtree.
    pub fn toggle_session_fold(&mut self, path: &str, cx: &mut Context<Self>) {
        let key = session_key(path);
        if !self.collapsed_sessions.remove(&key) {
            self.collapsed_sessions.insert(key);
        }
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Move a session into or out of the archive fold.
    pub fn toggle_archive(&mut self, path: &str, cx: &mut Context<Self>) {
        let key = session_key(path);
        // Remove returns whether it was there; absent means it now archives.
        if !self.archived_sessions.remove(&key) {
            self.archived_sessions.insert(key);
        }
        let mut list: Vec<String> = self.archived_sessions.iter().cloned().collect();
        list.sort();
        crate::settings::save_setting(|s| s.archived_sessions = list);
        self.sidebar_rows = self.sidebar_rows_now();
        cx.notify();
    }

    /// Expand or collapse a finished turn, and remember the choice per
    /// session so a reopened session reopens the same turns.
    pub fn toggle_turn_expanded(&mut self, ix: usize, cx: &mut Context<Self>) {
        let ix = ix as u64;
        if !self.expanded_turns.remove(&ix) {
            self.expanded_turns.insert(ix);
        }
        self.persist_expanded_turns();
        cx.notify();
    }

    /// Write the expanded-turn set of the current session into settings.
    /// A toggle is rare, so the little file write rides the click.
    fn persist_expanded_turns(&self) {
        let Some(file) = self.session_file.clone() else {
            return;
        };
        let key = session_key(&file);
        let mut turns: Vec<u64> = self.expanded_turns.iter().copied().collect();
        turns.sort_unstable();
        crate::settings::save_setting(|settings| {
            let list = &mut settings.expanded_turns;
            list.retain(|(existing, _)| *existing != key);
            if !turns.is_empty() {
                list.push((key, turns));
            }
            // Sessions whose every turn is folded again stop taking space;
            // the store stays bounded instead of growing forever.
            list.retain(|(_, turns)| !turns.is_empty());
            while list.len() > 128 {
                list.remove(0);
            }
        });
    }

    /// Reload the persisted expanded-turn set of the current session file;
    /// runs at the end of a history rebuild, the one point every open path
    /// (connect, switch, fork, clone) funnels through.
    fn restore_expanded_turns(&mut self) {
        self.expanded_turns.clear();
        let Some(file) = self.session_file.clone() else {
            return;
        };
        let key = session_key(&file);
        let persisted = crate::settings::Settings::load().expanded_turns;
        if let Some((_, turns)) = persisted.iter().find(|(existing, _)| *existing == key) {
            self.expanded_turns = turns.iter().copied().collect();
        }
    }

    /// Rename a session by path: the open one through Pi, any other by
    /// appending a `session_info` entry to its file.
    pub fn rename_session_at(&mut self, path: &str, name: String, cx: &mut Context<Self>) {
        let open = self
            .session_file
            .as_deref()
            .is_some_and(|current| session_key(current) == session_key(path));
        if open {
            self.rename_session(name, cx);
            return;
        }
        let name = name.trim().to_string();
        let path = path.to_string();
        cx.spawn(async move |this, cx| {
            let path_for_write = path.clone();
            let name_for_write = name.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    sessions::append_session_name(
                        std::path::Path::new(&path_for_write),
                        &name_for_write,
                    )
                })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(()) => {
                        // A blank name clears the title: the rescan below
                        // drops the row's name, so no title patch then.
                        if !name.is_empty() {
                            patch_session_title(&mut s.sidebar_rows, &path, &name);
                        }
                        s.refresh_sessions(cx);
                    }
                    Err(error) => s.push_notice(NoticeKind::Error, format!("rename: {error}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Ask pi to drop the queued steering and follow-up messages, leaving the
    /// run itself alone.
    pub fn clear_queue(&mut self, cx: &mut Context<Self>) {
        self.check_command(Command::ClearQueue, "clear_queue", cx);
        self.queued_steers.clear();
        self.queued_follow_ups.clear();
        cx.notify();
    }

    /// Send one message through the normal path while pinning which queue
    /// it lands in — the recall path re-queues the untouched chips on their
    /// original side regardless of the current delivery preference.
    fn send_text_as(&mut self, text: String, side: QueueChoice, cx: &mut Context<Self>) {
        let preference = self.queue_mode;
        self.queue_mode = side;
        self.send_text(text, cx);
        self.queue_mode = preference;
    }

    /// Recall one queued chip into the composer for editing. pi has no
    /// remove-one command, so the whole queue is cleared (pi echoes the
    /// texts back), the other chips re-queue on their original sides while
    /// the agent still runs, and the recalled text returns to the draft.
    /// If the agent settled during the round trip, re-sending would run
    /// those messages — the whole queue lands in the draft instead, joined
    /// after the recalled text.
    pub fn recall_queued(&mut self, side: QueueChoice, index: usize, cx: &mut Context<Self>) {
        let Some(text) = (match side {
            QueueChoice::Steer => self.queued_steers.get(index),
            QueueChoice::FollowUp => self.queued_follow_ups.get(index),
        })
        .cloned() else {
            return;
        };
        let Some(client) = self.client() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let cleared = cx
                .background_executor()
                .spawn(async move { client.request(Command::ClearQueue) })
                .await;
            this.update(cx, |s, cx| {
                let Ok(response) = cleared else {
                    let error = cleared.unwrap_err().to_string();
                    s.push_notice(NoticeKind::Error, error);
                    return;
                };
                if !response.success {
                    s.push_notice(
                        NoticeKind::Error,
                        i18n::t_arg(
                            cx,
                            "clear_queue_failed",
                            "e",
                            &response.error.unwrap_or_default(),
                        )
                        .to_string(),
                    );
                    return;
                }
                let Ok(Some(queue)) = response.data_as::<ClearedQueue>() else {
                    return;
                };
                // Pick the clicked text out of pi's echo (authoritative
                // order), keeping every other message with its side.
                let mut clicked = text.to_string();
                let mut others: Vec<(QueueChoice, String)> = Vec::new();
                for (ix, entry) in queue.steering.iter().enumerate() {
                    if side == QueueChoice::Steer && ix == index {
                        clicked = entry.clone();
                    }
                }
                for (ix, entry) in queue.follow_up.iter().enumerate() {
                    if side == QueueChoice::FollowUp && ix == index {
                        clicked = entry.clone();
                    }
                }
                for (ix, entry) in queue.steering.iter().enumerate() {
                    if !(side == QueueChoice::Steer && ix == index) {
                        others.push((QueueChoice::Steer, entry.clone()));
                    }
                }
                for (ix, entry) in queue.follow_up.iter().enumerate() {
                    if !(side == QueueChoice::FollowUp && ix == index) {
                        others.push((QueueChoice::FollowUp, entry.clone()));
                    }
                }
                // These optimistic rows leave with the queue; re-queued
                // messages come back through `send_text`, which re-adds
                // both the row and its pending mirror.
                for echoed in queue.steering.iter().chain(queue.follow_up.iter()) {
                    s.remove_last_user_text(echoed);
                }
                if s.streaming || s.turn_running {
                    for (queue_side, entry) in others {
                        s.send_text_as(entry, queue_side, cx);
                    }
                    s.restore_to_composer(&clicked);
                } else {
                    let mut merged = clicked;
                    for (_, entry) in &others {
                        if !merged.is_empty() {
                            merged.push_str("\n\n");
                        }
                        merged.push_str(entry);
                    }
                    s.restore_to_composer(&merged);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Rename the session. Pi keeps the name in the session file and reports
    /// it in `get_state`, so the header and the sidebar both follow. An empty
    /// name clears the title (pi's RPC refuses empty strings, so that path
    /// writes the file and reloads it instead).
    pub fn rename_session(&mut self, name: String, cx: &mut Context<Self>) {
        let name = name.trim().to_string();
        if name.is_empty() {
            self.clear_session_name(cx);
            return;
        }
        self.session_name = Some(name.clone());
        // The sidebar is rebuilt from disk later; patch the open session's row
        // now so the rename shows up without waiting for pi to write it.
        if let Some(file) = self.session_file.as_deref() {
            patch_session_title(&mut self.sidebar_rows, file, &name);
        }
        self.check_command(Command::SetSessionName { name }, "set_session_name", cx);
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// Drop the open session's title. pi has no RPC for this (its
    /// `set_session_name` rejects empty strings), so the clear is written as
    /// an empty `session_info` — the same entry pi uses to clear a title —
    /// and then the session is reloaded so pi's in-memory copy agrees.
    fn clear_session_name(&mut self, cx: &mut Context<Self>) {
        if self.streaming || self.turn_running {
            self.push_notice(NoticeKind::Warn, i18n::t(cx, "agent_busy").to_string());
            cx.notify();
            return;
        }
        let Some(file) = self.session_file.clone() else {
            // A draft has no file to write; nothing to clear yet.
            return;
        };
        if self.client().is_none() {
            return;
        }
        self.session_name = None;
        cx.spawn(async move |this, cx| {
            let path = PathBuf::from(&file);
            let written = cx
                .background_executor()
                .spawn(async move { sessions::append_session_name(&path, "") })
                .await;
            this.update(cx, |s, cx| {
                match written {
                    Ok(()) => {
                        s.refresh_sessions(cx);
                        // Reload the same file: pi re-reads it and its
                        // in-memory name goes with it, so a later get_state
                        // cannot resurrect the old title.
                        s.switch_session(PathBuf::from(&file), cx);
                    }
                    Err(error) => {
                        s.push_notice(NoticeKind::Error, format!("rename: {error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Fold a restored tool result into the changes panel. Assistant tool
    /// calls are seen before their results on the branch, so `write` content
    /// is available by the time its result arrives.
    fn record_history_change(
        &mut self,
        result: &pi_rpc::protocol::ToolResultMessage,
        calls: &HashMap<String, pi_rpc::protocol::ToolCall>,
    ) {
        match result.tool_name.as_str() {
            "edit" => {
                let patch = result
                    .details
                    .as_ref()
                    .and_then(|details| details.get("patch"))
                    .and_then(|patch| patch.as_str());
                match patch {
                    Some(patch) => self.record_patch(patch),
                    None => log::debug!("restored edit held no patch"),
                }
            }
            "write" => {
                if let Some(call) = calls.get(&result.tool_call_id)
                    && let (Some(path), Some(content)) = (
                        call.arguments.get("path").and_then(|value| value.as_str()),
                        call.arguments
                            .get("content")
                            .and_then(|value| value.as_str()),
                    )
                {
                    self.record_write(path, content);
                }
            }
            _ => {}
        }
    }

    /// Record a finished `edit` tool call from the unified patch Pi reports.
    fn record_patch(&mut self, patch: &str) {
        match parse_patch(patch) {
            Some((path, hunks)) => self.add_change(&path, hunks),
            None => log::debug!("edit result held no patch to show"),
        }
    }

    /// Record a finished `write` tool call; its new text is all that is left.
    fn record_write(&mut self, path: &str, content: &str) {
        let hunks = added_stretches(content);
        if !hunks.is_empty() {
            self.add_change(path, hunks);
        }
    }

    /// Merge one file's hunks into the panel's list, newest file first.
    fn add_change(&mut self, path: &str, hunks: Vec<Stretch>) {
        let key = self.change_key(path);
        let display = self.display_path(path);
        let (added, removed) = stretches_stat(&hunks);
        self.changes_seq += 1;
        let touched = self.changes_seq;
        if let Some(existing) = self.changes.iter_mut().find(|change| change.key == key) {
            existing.added += added;
            existing.removed += removed;
            let mut all = (*existing.stretches).clone();
            all.extend(hunks);
            existing.stretches = std::rc::Rc::new(all);
            existing.touched = touched;
        } else {
            self.changes.push(ChangeFile {
                key,
                path: display.into(),
                added,
                removed,
                stretches: std::rc::Rc::new(hunks),
                touched,
            });
        }
        self.changes
            .sort_by_key(|change| std::cmp::Reverse(change.touched));
    }

    /// A file's identity: absolute, `/`-separated, lowercased on Windows.
    fn change_key(&self, path: &str) -> String {
        let absolute = if Path::new(path).is_absolute() {
            path.to_string()
        } else if let Some(cwd) = &self.cwd {
            cwd.join(path).to_string_lossy().into_owned()
        } else {
            path.to_string()
        };
        let key = normalize_path(&absolute);
        if cfg!(windows) {
            key.to_lowercase()
        } else {
            key
        }
    }

    /// The path to show: relative to the project when the file lives inside
    /// it, `/`-separated either way.
    fn display_path(&self, path: &str) -> String {
        let file = PathBuf::from(path);
        if file.is_absolute() {
            if let Some(cwd) = &self.cwd
                && let Ok(rest) = file.strip_prefix(cwd)
            {
                return normalize_path(&rest.to_string_lossy());
            }
            // Outside the project, the tail is what tells files apart.
            let normalized = normalize_path(path);
            let mut parts = normalized.rsplit('/');
            let name = parts.next().unwrap_or(&normalized);
            return match parts.next() {
                Some(dir) => format!("…/{dir}/{name}"),
                None => normalized,
            };
        }
        path.trim_start_matches("./").replace('\\', "/")
    }

    /// Forget the session's file changes as its transcript goes.
    fn clear_changes(&mut self) {
        self.changes.clear();
        self.changes_seq = 0;
        self.pending_writes.clear();
    }

    /// Stage an image for the next prompt, localizing the failure reason.
    pub fn stage_image(&mut self, name: Option<String>, bytes: Vec<u8>, cx: &App) -> bool {
        match self.stage_image_impl(name, bytes) {
            Ok(()) => true,
            Err(ImageStageError::Unsupported) => {
                self.push_notice(
                    NoticeKind::Error,
                    i18n::t(cx, "image_unsupported").to_string(),
                );
                false
            }
            Err(ImageStageError::TooLarge { size, max }) => {
                self.push_notice(
                    NoticeKind::Error,
                    i18n::t_arg(
                        cx,
                        "image_too_large",
                        "d",
                        &format!("{} MB > {} MB", size / 1024 / 1024, max / 1024 / 1024),
                    )
                    .to_string(),
                );
                false
            }
        }
    }

    fn stage_image_impl(
        &mut self,
        name: Option<String>,
        bytes: Vec<u8>,
    ) -> Result<(), ImageStageError> {
        let Some((mime, ext)) = sniff_image(&bytes) else {
            return Err(ImageStageError::Unsupported);
        };
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(ImageStageError::TooLarge {
                size: bytes.len(),
                max: MAX_IMAGE_BYTES,
            });
        }
        let key = format!("img-{}", self.next_image_key);
        self.next_image_key += 1;
        let name = name.unwrap_or_else(|| format!("{key}.{ext}"));

        // The bytes go to a temp file so the chip can show a real thumbnail;
        // providers cap images well below this anyway.
        let preview = preview_dir().join(format!("{key}.{ext}"));
        if std::fs::create_dir_all(preview.parent().unwrap_or(std::path::Path::new("."))).is_ok()
            && let Err(error) = std::fs::write(&preview, &bytes)
        {
            log::warn!("attachment preview write failed: {error}");
        }

        self.pending_images.push(PendingImage {
            key,
            name,
            mime: mime.into(),
            data: Arc::new(bytes),
            preview,
        });
        Ok(())
    }

    pub fn remove_image(&mut self, key: &str) {
        if let Some(index) = self
            .pending_images
            .iter()
            .position(|image| image.key == key)
        {
            let removed = self.pending_images.remove(index);
            let _ = std::fs::remove_file(&removed.preview);
        }
    }

    /// Drop every staged image and its preview files.
    pub fn clear_images(&mut self) {
        for image in self.pending_images.drain(..) {
            let _ = std::fs::remove_file(&image.preview);
        }
    }

    /// Send an extension-dialog response and close the dialog. A no-op when
    /// a different dialog (or none) is pending, e.g. after pi's own timeout.
    fn answer_dialog(&mut self, id: &str, response: Command, cx: &mut Context<Self>) {
        let matches = self
            .pending_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.id == id);
        if !matches {
            return;
        }
        if let Some(client) = self.client()
            && let Err(error) = client.send_uncorrelated(response)
        {
            log::warn!("state: failed to answer extension dialog: {error}");
        }
        self.pending_dialog = None;
        cx.notify();
    }

    /// The user picked `value` in a select, or submitted input/editor text.
    pub fn answer_dialog_value(&mut self, id: &str, value: String, cx: &mut Context<Self>) {
        self.answer_dialog(
            id,
            Command::ExtensionUiResponse {
                id: id.to_string(),
                value: Some(value),
                confirmed: None,
                cancelled: None,
            },
            cx,
        );
    }

    /// The user answered a confirm dialog.
    pub fn answer_dialog_confirm(&mut self, id: &str, confirmed: bool, cx: &mut Context<Self>) {
        self.answer_dialog(
            id,
            Command::ExtensionUiResponse {
                id: id.to_string(),
                value: None,
                confirmed: Some(confirmed),
                cancelled: None,
            },
            cx,
        );
    }

    /// The user dismissed the dialog, or its timeout elapsed.
    pub fn cancel_dialog(&mut self, id: &str, cx: &mut Context<Self>) {
        self.answer_dialog(
            id,
            Command::ExtensionUiResponse {
                id: id.to_string(),
                value: None,
                confirmed: None,
                cancelled: Some(true),
            },
            cx,
        );
    }

    /// Mirror pi's dialog timeout client-side.
    pub fn expire_dialog(&mut self, id: &str, cx: &mut Context<Self>) {
        let still_pending = self
            .pending_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.id == id);
        if still_pending {
            log::info!("state: extension dialog {id} timed out on our side");
            self.cancel_dialog(id, cx);
        }
    }

    /// Fetch the `/` command list pi offers (extensions, templates, skills).
    fn load_commands(&self, cx: &Context<Self>) {
        let Some(client) = self.client() else { return };
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let response = client.request(Command::GetCommands)?;
                    if !response.success {
                        anyhow::bail!("get_commands failed: {:?}", response.error);
                    }
                    response.data_as::<pi_rpc::protocol::AvailableCommands>()
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                if let Ok(Some(payload)) = result {
                    log::info!("state: {} commands available", payload.commands.len());
                    s.commands = payload.commands;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Walk the project for the `@` mention list. A convenience index, not a
    /// git-aware one: it skips the heavy directories most projects have.
    fn scan_workspace_files(&self, cx: &Context<Self>) {
        let Some(root) = self.cwd.clone() else { return };
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move { workspace_files(&root) })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                log::info!("state: {} files indexed for @", files.len());
                s.workspace_files = files;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load_history(&self, cx: &Context<Self>) {
        let Some(client) = self.client() else { return };
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let entries = client.request(Command::GetEntries { since: None })?;
                    if !entries.success {
                        anyhow::bail!("get_entries failed: {:?}", entries.error);
                    }
                    entries.data_as::<pi_rpc::protocol::SessionEntries>()
                })
                .await;
            this.update(cx, |s, cx| {
                // A slow `get_entries` from an old session must not replace
                // the transcript the user has already moved on to.
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok(Some(payload)) => {
                        log::info!(
                            "state: history loaded, {} entries (leaf {:?})",
                            payload.entries.len(),
                            payload.leaf_id
                        );
                        let compacted = i18n::t(cx, "context_compacted").to_string();
                        let branch = i18n::t(cx, "branch_left").to_string();
                        s.load_entries(
                            &payload.entries,
                            payload.leaf_id.as_deref(),
                            &compacted,
                            &branch,
                        );
                    }
                    Ok(None) => {}
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Everything a successful fork implies: pi has rebound, so the
    /// transcript rebuilds around the new leaf.
    fn finish_fork(&mut self, cx: &mut Context<Self>) {
        self.session_gen += 1;
        self.transcript.clear();
        self.expanded_turns.clear();
        self.turn_running = false;
        self.clear_changes();
        self.session_name = None;
        self.stats = None;
        self.session_epoch += 1;
        self.session_tree = None;
        self.pending_steers.clear();
        self.pending_follow_ups.clear();
        self.query_state(cx);
        self.load_history(cx);
        self.refresh_stats(cx);
        self.refresh_sessions(cx);
    }

    /// Fork the open session from the user prompt at `occurrence`: pi
    /// branches before that prompt into a new session and rebinds, so the
    /// transcript rebuilds without it — and the prompt's text returns to the
    /// composer for re-editing, pi's `/tree` flow at file granularity.
    pub fn fork_turn(&mut self, user_text: &str, occurrence: usize, cx: &mut Context<Self>) {
        if self.conn != Conn::Live {
            return;
        }
        if self.streaming || self.turn_running {
            self.push_notice(NoticeKind::Warn, i18n::t(cx, "agent_busy").to_string());
            cx.notify();
            return;
        }
        let Some(client) = self.client() else { return };
        let user_text = user_text.to_string();
        self.session_gen += 1;
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let user_text = user_text.clone();
                    async move {
                        let listing = client.request(Command::GetForkMessages)?;
                        if !listing.success {
                            anyhow::bail!("get_fork_messages failed: {:?}", listing.error);
                        }
                        let messages = listing
                            .data_as::<pi_rpc::protocol::ForkMessages>()?
                            .unwrap_or_default()
                            .messages;
                        let entry_id = messages
                            .iter()
                            .filter(|message| message.text == user_text)
                            .nth(occurrence)
                            .map(|message| message.entry_id.clone())
                            .ok_or_else(|| anyhow::anyhow!("fork point not found"))?;
                        let forked = client.request(Command::Fork { entry_id })?;
                        if !forked.success {
                            anyhow::bail!("fork failed: {:?}", forked.error);
                        }
                        Ok(session_action_cancelled(&forked))
                    }
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok(cancelled) => {
                        if cancelled {
                            s.push_notice(
                                NoticeKind::Warn,
                                i18n::t(cx, "session_cancelled").to_string(),
                            );
                        } else {
                            // Pi rebound to the fork; rebuild around it. The
                            // fork lands before the prompt, so the prompt is
                            // not in the new session — hand it back for
                            // re-editing.
                            s.finish_fork(cx);
                            s.restore_to_composer(&user_text);
                        }
                    }
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Fetch the open session's branch tree for the right panel: `get_tree`
    /// from live pi, the session file itself otherwise (its last entry is
    /// the leaf pi loads). A stale answer from a session the user already
    /// left is dropped.
    pub fn refresh_session_tree(&self, cx: &Context<Self>) {
        let generation = self.session_gen;
        let client = self.client();
        let file = self.session_file.clone();
        cx.spawn(async move |this, cx| {
            let result: anyhow::Result<Vec<TreeRow>> = cx
                .background_executor()
                .spawn(async move {
                    if let Some(client) = client
                        && let Ok(response) = client.request(Command::GetTree)
                        && response.success
                        && let Ok(Some(tree)) = response.data_as::<pi_rpc::protocol::SessionTree>()
                    {
                        return Ok(flatten_nodes(&tree.tree, tree.leaf_id.as_deref()));
                    }
                    let path = file.ok_or_else(|| anyhow::anyhow!("no open session"))?;
                    let entries = sessions::read_session_entries(std::path::Path::new(&path))?;
                    Ok(flatten_entries(&entries))
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok(rows) => s.session_tree = Some(rows),
                    Err(error) => log::warn!("session tree: {error}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Fork the open session at a user prompt's entry — the branch tree's
    /// affordance for the same flow as the transcript's hover fork. pi
    /// branches before that prompt, rebinds, and reports its text so it can
    /// go back to the composer for re-editing.
    pub fn fork_entry(&mut self, entry_id: &str, cx: &mut Context<Self>) {
        if self.conn != Conn::Live {
            return;
        }
        if self.streaming || self.turn_running {
            self.push_notice(NoticeKind::Warn, i18n::t(cx, "agent_busy").to_string());
            cx.notify();
            return;
        }
        let Some(client) = self.client() else { return };
        let entry_id = entry_id.to_string();
        self.session_gen += 1;
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let entry_id = entry_id.clone();
                    async move {
                        let forked = client.request(Command::Fork { entry_id })?;
                        if !forked.success {
                            anyhow::bail!("fork failed: {:?}", forked.error);
                        }
                        let cancelled = session_action_cancelled(&forked);
                        let text = forked
                            .data
                            .as_ref()
                            .and_then(|data| data.get("text"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string);
                        Ok((cancelled, text))
                    }
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok((true, _)) => {
                        s.push_notice(
                            NoticeKind::Warn,
                            i18n::t(cx, "session_cancelled").to_string(),
                        );
                    }
                    Ok((false, text)) => {
                        s.finish_fork(cx);
                        if let Some(text) = text {
                            s.restore_to_composer(&text);
                        }
                    }
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Duplicate a session's active branch into a new session. Forking a
    /// session that is not open switches to it for the clone and then back,
    /// so the user's place survives; forking the open one leaves the clone
    /// active, as the fork is the continuation.
    pub fn fork_session(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.conn != Conn::Live {
            return;
        }
        if self.streaming || self.turn_running {
            self.push_notice(NoticeKind::Warn, i18n::t(cx, "agent_busy").to_string());
            cx.notify();
            return;
        }
        let Some(client) = self.client() else { return };
        let target = path.to_string();
        let original = self.session_file.clone();
        self.session_gen += 1;
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let target = target.clone();
                    let original = original.clone();
                    async move {
                        let same = |a: &str, b: &str| session_key(a) == session_key(b);
                        let forking_elsewhere =
                            original.as_deref().is_none_or(|open| !same(open, &target));
                        if forking_elsewhere {
                            let switched = client.request(Command::SwitchSession {
                                session_path: target.clone(),
                            })?;
                            if !switched.success {
                                anyhow::bail!("switch_session failed: {:?}", switched.error);
                            }
                            if session_action_cancelled(&switched) {
                                return Ok(None);
                            }
                        }
                        let cloned = client.request(Command::Clone)?;
                        if !cloned.success {
                            anyhow::bail!("clone failed: {:?}", cloned.error);
                        }
                        if session_action_cancelled(&cloned) {
                            return Ok(None);
                        }
                        let fork_cwd = sessions::read_session_cwd(std::path::Path::new(&target));
                        let mut restored = !forking_elsewhere;
                        if forking_elsewhere && let Some(back) = original.as_deref() {
                            let switched = client.request(Command::SwitchSession {
                                session_path: back.to_string(),
                            })?;
                            restored = switched.success && !session_action_cancelled(&switched);
                        }
                        // True when the open session is the one we started on.
                        Ok(Some((restored, fork_cwd)))
                    }
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok(Some((active_is_original, fork_cwd))) => {
                        if active_is_original {
                            // Back where the user was: only the list grew.
                            s.query_state(cx);
                        } else {
                            // The clone is active now; rebuild around it.
                            s.transcript.clear();
                            s.expanded_turns.clear();
                            s.turn_running = false;
                            s.clear_changes();
                            s.session_name = None;
                            s.stats = None;
                            s.session_epoch += 1;
                            s.pending_steers.clear();
                            s.pending_follow_ups.clear();
                            s.apply_session_cwd(fork_cwd, cx);
                            s.query_state(cx);
                            s.load_history(cx);
                            s.refresh_stats(cx);
                        }
                        s.refresh_sessions(cx);
                    }
                    Ok(None) => s.push_notice(
                        NoticeKind::Warn,
                        i18n::t(cx, "session_cancelled").to_string(),
                    ),
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Drop the session and return to the welcome screen.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.session_gen += 1;
        // Retire the event pump too: records already in flight must not fold
        // into a transcript the next connect is about to build.
        self.conn_gen += 1;
        if let Some(client) = self.client.take() {
            client.shutdown();
        }
        // A pending reconnect timer must not fire after the user left.
        self.recovering = None;
        self.conn = Conn::Idle;
        self.transcript.clear();
        self.expanded_turns.clear();
        self.turn_running = false;
        self.clear_changes();
        self.streaming = false;
        self.stats = None;
        self.session_name = None;
        self.draft_session_file = None;
        self.awaiting_new_session_file = false;
        self.sidebar_rows = self.sidebar_rows_now();
        self.pending_steers.clear();
        self.pending_follow_ups.clear();
        self.queued_steers.clear();
        self.queued_follow_ups.clear();
        self.pending_dialog = None;
        self.pending_composer_text = None;
        self.notices.clear();
        self.retrying = false;
        cx.notify();
    }

    /// Reconnect to the last project/session after a crash or failed start.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        let directory = self
            .cwd
            .clone()
            .or_else(|| self.last_project.clone().map(PathBuf::from));
        if let Some(directory) = directory {
            self.connect(directory, self.session_file.clone(), Vec::new(), cx);
        }
    }

    /// Consume the client's broadcast into the transcript until it ends.
    fn start_pump(&self, generation: u64, client: PiClient, cx: &Context<Self>) {
        let events = Arc::new(client.subscribe());
        cx.spawn(async move |this, cx| {
            loop {
                let rx = Arc::clone(&events);
                let next = cx
                    .background_executor()
                    .spawn(async move { rx.recv() })
                    .await;
                match next {
                    Ok(event) => {
                        let batch = Arc::clone(&events);
                        let keep_going = this.update(cx, |s, cx| {
                            // Events from a replaced pi must never reach the
                            // new session's transcript or read as a crash.
                            if generation != s.conn_gen {
                                return;
                            }
                            s.on_client_event(event, cx);
                            // Drain what queued while we waited and notify
                            // once per burst instead of once per delta.
                            for _ in 0..256 {
                                match batch.try_recv() {
                                    Ok(event) => s.on_client_event(event, cx),
                                    Err(_) => break,
                                }
                            }
                            cx.notify();
                        });
                        if keep_going.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .detach();
    }

    // -- sidebar ------------------------------------------------------------

    /// Rescan `~/.pi/agent/sessions` in the background, reusing cached
    /// summaries for files that have not changed.
    pub fn refresh_sessions(&self, cx: &Context<Self>) {
        let scanner = Arc::clone(&self.session_scan);
        cx.spawn(async move |this, cx| {
            let groups = cx
                .background_executor()
                .spawn(async move {
                    let Some(dir) = sessions::default_session_dir() else {
                        return Vec::new();
                    };
                    match scanner.lock() {
                        Ok(mut scanner) => scanner.scan(&dir).unwrap_or_else(|error| {
                            log::warn!("session scan failed: {error}");
                            Vec::new()
                        }),
                        Err(error) => {
                            log::warn!("session scan cache poisoned: {error}");
                            Vec::new()
                        }
                    }
                })
                .await;
            this.update(cx, |s, cx| {
                s.session_groups = merge_user_projects(groups, &s.user_projects);
                // The file exists now, so the scan took the draft row over.
                let draft_listed = s.draft_session_file.as_deref().is_some_and(|draft| {
                    let key = session_key(draft);
                    s.session_groups.iter().any(|group| {
                        group
                            .sessions
                            .iter()
                            .any(|session| session_key(&session.path.to_string_lossy()) == key)
                    })
                });
                if draft_listed {
                    s.draft_session_file = None;
                }
                s.sidebar_rows = s.sidebar_rows_now();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // -- actions ------------------------------------------------------------

    /// Send a prompt, or steer the running agent. The optimistic user bubble
    /// appears immediately; on rejection it is removed and its text restored
    /// to the composer.
    pub fn send_text(&mut self, text: String, cx: &mut Context<Self>) {
        // `!cmd` runs a shell command instead of prompting; `!!cmd` sends
        // the literal text with one bang.
        if let Some(rest) = text.strip_prefix('!') {
            if let Some(literal) = rest.strip_prefix('!') {
                if !literal.trim().is_empty() {
                    self.send_text(literal.trim().to_string(), cx);
                    return;
                }
            } else if !rest.trim().is_empty() {
                self.run_shell_command(rest.trim(), false, cx);
                return;
            }
        }
        if (text.trim().is_empty() && self.pending_images.is_empty()) || self.conn != Conn::Live {
            return;
        }
        let Some(client) = self.client() else { return };
        // Every staged image rides along; pi wants base64 in the JSON.
        let images = (!self.pending_images.is_empty()).then(|| {
            self.pending_images
                .iter()
                .map(|image| pi_rpc::protocol::ImageInput {
                    content_type: "image",
                    data: base64::engine::general_purpose::STANDARD.encode(image.data.as_slice()),
                    mime_type: image.mime.clone(),
                })
                .collect::<Vec<_>>()
        });
        // `turn_running` is set the moment a prompt is sent, before pi's
        // `agent_start` arrives; use it too so a fast second message steers
        // instead of issuing a second prompt.
        let steering = self.streaming || self.turn_running;
        let follow = steering && self.queue_mode == QueueChoice::FollowUp;
        let command = if steering {
            // Extension/prompt-template commands are not allowed through
            // `steer`; pi expands them on a prompt with streamingBehavior.
            if text.trim_start().starts_with('/') {
                Command::Prompt {
                    message: text.clone(),
                    images,
                    streaming_behavior: Some(if follow {
                        StreamingBehavior::FollowUp
                    } else {
                        StreamingBehavior::Steer
                    }),
                }
            } else if follow {
                Command::FollowUp {
                    message: text.clone(),
                    images,
                }
            } else {
                Command::Steer {
                    message: text.clone(),
                    images,
                }
            }
        } else {
            Command::Prompt {
                message: text.clone(),
                images,
                streaming_behavior: None,
            }
        };
        // The staged images leave with the message, whatever its fate. Keep
        // them on the transcript row so the prompt is not blank; sharing the
        // arc means the send copies no bytes, and the row decodes on first
        // paint rather than here.
        let user_images = self
            .pending_images
            .iter()
            .map(|image| UserImage {
                name: image.name.clone(),
                stored: StoredImage::from_bytes(Arc::clone(&image.data), &image.mime),
            })
            .collect();
        self.clear_images();
        self.transcript.push(TranscriptItem::User {
            text: text.clone().into(),
            time: Some(now_secs()),
            images: user_images,
        });
        if follow {
            self.pending_follow_ups.push(text.clone());
        } else if steering {
            self.pending_steers.push(text.clone());
        } else {
            // A fresh turn: its status line sits under this prompt, clocking
            // the work until the agent settles.
            self.transcript.push(TranscriptItem::Turn {
                started: Instant::now(),
                took: None,
            });
            self.turn_running = true;
            self.spawn_turn_ticker(cx);
        }
        cx.notify();

        let label = if follow {
            "follow_up"
        } else if steering {
            "steer"
        } else {
            "prompt"
        };
        let restore = text.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(command) })
                .await;
            this.update(cx, |s, cx| {
                // `handled` means an extension consumed the prompt and no run
                // follows — no settled event will come, so the optimistic
                // turn clock must go now or it would tick forever.
                let handled = matches!(
                    &result,
                    Ok(response)
                        if response
                            .data
                            .as_ref()
                            .and_then(|data| data.get("disposition"))
                            .and_then(serde_json::Value::as_str)
                            == Some("handled")
                );
                let failure = match &result {
                    Ok(response) if response.success => None,
                    Ok(response) => Some(response.error.clone().unwrap_or_default()),
                    Err(error) => Some(error.to_string()),
                };
                if handled {
                    s.finish_running_turn();
                }
                if let Some(error) = failure {
                    s.remove_last_user_text(&text);
                    if !steering {
                        // The optimistic status line has no run behind it:
                        // drop it, or its clock ticks forever.
                        if matches!(
                            s.transcript.last(),
                            Some(TranscriptItem::Turn { took: None, .. })
                        ) {
                            s.transcript.pop();
                            s.turn_running = false;
                        }
                    }
                    if follow {
                        s.pending_follow_ups.retain(|pending| pending != &text);
                    } else if steering {
                        s.pending_steers.retain(|pending| pending != &text);
                    }
                    s.restore_to_composer(&restore);
                    s.push_notice(NoticeKind::Error, format!("{label}: {error}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn remove_last_user_text(&mut self, text: &str) {
        if let Some(index) = self
            .transcript
            .iter()
            .rposition(|item| matches!(item, TranscriptItem::User { text: t, .. } if t == text))
        {
            self.transcript.remove(index);
            self.open_view_ix = None;
            // Turn folds are keyed by transcript index; keep them pointing at
            // the same rows after the removal.
            self.expanded_turns = self
                .expanded_turns
                .iter()
                .filter_map(|turn| {
                    let turn = *turn as usize;
                    match turn.cmp(&index) {
                        std::cmp::Ordering::Less => Some(turn as u64),
                        std::cmp::Ordering::Equal => None,
                        std::cmp::Ordering::Greater => Some((turn - 1) as u64),
                    }
                })
                .collect();
        }
    }

    fn restore_to_composer(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.pending_composer_text = Some(match self.pending_composer_text.take() {
            Some(existing) if !existing.is_empty() => format!("{existing}\n{text}"),
            _ => text.to_string(),
        });
    }

    /// Abort the running turn but leave the queue alone: whatever the user
    /// submitted while the agent ran stays queued and becomes the next
    /// turn's input. The composer's contextual stop button uses this; Esc
    /// keeps the full stop (queue cleared, texts restored to the composer).
    pub fn abort_turn(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            // No client to ask, but the UI must not keep claiming a run.
            self.streaming = false;
            self.finish_running_turn();
            self.finalize_open_views();
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let aborted = cx
                .background_executor()
                .spawn(async move { client.request(Command::Abort) })
                .await;
            this.update(cx, |s, cx| {
                if let Ok(response) = aborted
                    && !response.success
                {
                    s.push_notice(
                        NoticeKind::Error,
                        format!("abort: {}", response.error.unwrap_or_default()),
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Interactive Esc semantics: drop queued steering, then abort the run.
    ///
    /// pi returns the cleared messages' text, and the documented Esc behavior
    /// is to put it back in the editor, so the user does not lose what they
    /// typed while the agent was running.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client() else {
            // No client to ask, but the UI must not keep claiming a run.
            self.streaming = false;
            self.finish_running_turn();
            self.finalize_open_views();
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let (cleared, aborted) = cx
                .background_executor()
                .spawn(async move {
                    let cleared = client.request(Command::ClearQueue);
                    let aborted = client.request(Command::Abort);
                    (cleared, aborted)
                })
                .await;
            this.update(cx, |s, cx| {
                match cleared {
                    Ok(response) if response.success => {
                        if let Ok(Some(queue)) = response.data_as::<ClearedQueue>() {
                            for text in queue.steering.iter().chain(queue.follow_up.iter()) {
                                s.remove_last_user_text(text);
                            }
                            let restored = queue
                                .steering
                                .iter()
                                .chain(queue.follow_up.iter())
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("\n");
                            s.restore_to_composer(&restored);
                        }
                        s.pending_steers.clear();
                        s.pending_follow_ups.clear();
                    }
                    Ok(response) => s.push_notice(
                        NoticeKind::Error,
                        i18n::t_arg(
                            cx,
                            "clear_queue_failed",
                            "e",
                            &response.error.unwrap_or_default(),
                        )
                        .to_string(),
                    ),
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                // Abort responds when pi is idle. Only then may the local
                // state stop claiming a run; a failed abort leaves pi
                // possibly running, so keep the status live and show why.
                let abort_ok = match &aborted {
                    Ok(response) if response.success => true,
                    Ok(response) => {
                        s.push_notice(
                            NoticeKind::Error,
                            format!("abort: {}", response.error.clone().unwrap_or_default()),
                        );
                        false
                    }
                    Err(error) => {
                        s.push_notice(NoticeKind::Error, error.to_string());
                        false
                    }
                };
                if abort_ok {
                    s.streaming = false;
                    s.finish_running_turn();
                    s.finalize_open_views();
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Start a fresh session in the same project. The transcript is only
    /// cleared after pi accepts the switch, so a cancelled or failed command
    /// leaves the current conversation intact.
    pub fn new_chat(&mut self, cx: &mut Context<Self>) {
        if self.conn != Conn::Live {
            return;
        }
        if self.streaming || self.turn_running {
            self.push_notice(NoticeKind::Warn, i18n::t(cx, "agent_busy").to_string());
            cx.notify();
            return;
        }
        let Some(client) = self.client() else { return };
        self.session_gen += 1;
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    client.request(Command::NewSession {
                        parent_session: None,
                    })
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok(response) if response.success => {
                        if session_action_cancelled(&response) {
                            s.push_notice(
                                NoticeKind::Warn,
                                i18n::t(cx, "session_cancelled").to_string(),
                            );
                        } else {
                            s.transcript.clear();
                            s.expanded_turns.clear();
                            s.turn_running = false;
                            s.clear_changes();
                            s.session_name = None;
                            s.stats = None;
                            s.session_epoch += 1;
                            s.pending_steers.clear();
                            s.pending_follow_ups.clear();
                            // The new session starts unsaved: pi assigns its
                            // file path now and writes the file on the first
                            // reply. Follow the path so the sidebar can show
                            // the row before that happens.
                            s.draft_session_file = None;
                            s.awaiting_new_session_file = true;
                            if let Some(cwd) =
                                s.cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned())
                            {
                                s.collapsed_projects.remove(&cwd);
                            }
                            s.sidebar_rows = s.sidebar_rows_now();
                            s.query_state(cx);
                            s.refresh_stats(cx);
                            s.refresh_sessions(cx);
                        }
                    }
                    Ok(response) => s.push_notice(
                        NoticeKind::Error,
                        format!("new_session: {}", response.error.unwrap_or_default()),
                    ),
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Load a past session into the running pi process and rebuild the
    /// transcript from its entries. The transcript is cleared only once pi
    /// accepts the switch.
    pub fn switch_session(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.conn != Conn::Live {
            return;
        }
        if self.streaming || self.turn_running {
            self.push_notice(NoticeKind::Warn, i18n::t(cx, "agent_busy").to_string());
            cx.notify();
            return;
        }
        let Some(client) = self.client() else { return };
        let session_file = path.to_string_lossy().into_owned();
        self.session_gen += 1;
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let path = path.clone();
                    async move {
                        let switched = client.request(Command::SwitchSession {
                            session_path: path.to_string_lossy().into_owned(),
                        })?;
                        if !switched.success {
                            anyhow::bail!("switch_session failed: {:?}", switched.error);
                        }
                        let cancelled = session_action_cancelled(&switched);
                        // pi rebinds its own runtime to the session's cwd;
                        // pido must follow so `@` and last_project agree.
                        let cwd = sessions::read_session_cwd(&path);
                        Ok((cancelled, cwd))
                    }
                })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                match result {
                    Ok((cancelled, cwd)) => {
                        if cancelled {
                            s.push_notice(
                                NoticeKind::Warn,
                                i18n::t(cx, "session_cancelled").to_string(),
                            );
                        } else {
                            s.transcript.clear();
                            s.expanded_turns.clear();
                            s.turn_running = false;
                            s.clear_changes();
                            s.session_name = None;
                            s.stats = None;
                            s.session_epoch += 1;
                            s.pending_steers.clear();
                            s.pending_follow_ups.clear();
                            // Any draft belonged to the session being left.
                            s.draft_session_file = None;
                            s.awaiting_new_session_file = false;
                            s.remember_session_file(Some(&session_file));
                            s.apply_session_cwd(cwd, cx);
                            s.sidebar_rows = s.sidebar_rows_now();
                            // Refresh name/model/session-file, then rebuild
                            // the transcript from the switched session.
                            s.query_state(cx);
                            s.load_history(cx);
                            s.refresh_stats(cx);
                        }
                    }
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Move pido's project context (cwd, `@` index, slash commands,
    /// last_project) to follow a switched session.
    fn apply_session_cwd(&mut self, cwd: Option<String>, cx: &Context<Self>) {
        let Some(cwd) = cwd else { return };
        let path = PathBuf::from(&cwd);
        if self.cwd.as_deref() == Some(path.as_path()) {
            return;
        }
        self.cwd = Some(path);
        self.last_project = Some(cwd.clone());
        crate::settings::save_setting(|s| s.last_project = Some(cwd));
        self.scan_workspace_files(cx);
        self.load_commands(cx);
    }

    pub fn set_model(&mut self, provider: &str, model_id: &str, cx: &mut Context<Self>) {
        let Some(model) = self
            .models
            .iter()
            .find(|m| m.id == model_id && m.provider.as_deref().unwrap_or_default() == provider)
            .cloned()
        else {
            return;
        };
        let Some(client) = self.client() else { return };
        let previous_model = self.current_model.clone();
        let previous_levels = self.thinking_levels.clone();
        self.current_model = Some(model);
        let provider = provider.to_string();
        let model_id = model_id.to_string();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::SetModel { provider, model_id }) })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(response) if response.success => {
                        // Thinking levels change with the model.
                        s.refresh_thinking_levels(cx);
                    }
                    Ok(response) => {
                        s.current_model = previous_model;
                        s.thinking_levels = previous_levels;
                        s.push_notice(
                            NoticeKind::Error,
                            format!("set_model: {}", response.error.unwrap_or_default()),
                        );
                    }
                    Err(error) => {
                        s.current_model = previous_model;
                        s.thinking_levels = previous_levels;
                        s.push_notice(NoticeKind::Error, error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn set_thinking(&mut self, level: ThinkingLevel, cx: &mut Context<Self>) {
        if level == ThinkingLevel::Unknown {
            return;
        }
        let Some(client) = self.client() else { return };
        let previous = self.thinking_level;
        self.thinking_level = Some(level);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::SetThinkingLevel { level }) })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(response) if response.success => {}
                    Ok(response) => {
                        s.thinking_level = previous;
                        s.push_notice(
                            NoticeKind::Error,
                            format!("set_thinking: {}", response.error.unwrap_or_default()),
                        );
                    }
                    Err(error) => {
                        s.thinking_level = previous;
                        s.push_notice(NoticeKind::Error, error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // -- updates ------------------------------------------------------------

    pub fn compact_now(&mut self, cx: &Context<Self>) {
        self.check_command(
            Command::Compact {
                custom_instructions: None,
            },
            "compact",
            cx,
        );
    }

    /// Pick where a message typed mid-run goes. Client-side only: pi takes
    /// whichever command each message carries.
    pub fn set_queue_mode(&mut self, mode: QueueChoice, cx: &mut Context<Self>) {
        if self.queue_mode == mode {
            return;
        }
        self.queue_mode = mode;
        crate::settings::save_setting(|s| s.queue_mode = Some(mode.key().to_string()));
        cx.notify();
    }

    /// Run a shell command directly (pi's `bash` command). Its output
    /// streams into a transcript row while it runs, and joins the model's
    /// context on the next prompt unless `exclude_from_context`.
    pub fn run_shell_command(
        &mut self,
        command: &str,
        exclude_from_context: bool,
        cx: &mut Context<Self>,
    ) {
        if self.conn != Conn::Live || command.trim().is_empty() {
            return;
        }
        let Some(client) = self.client() else { return };
        let id = format!("shell-{}", self.next_shell_id);
        self.next_shell_id += 1;
        self.transcript.push(TranscriptItem::Shell {
            id: id.clone(),
            command: command.to_string(),
            output: String::new(),
            running: true,
        });
        cx.notify();

        let command = command.to_string();
        let request_id = id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    // The request id doubles as the bash-output event id, so
                    // `bash_execution_update` chunks can find this row.
                    client.request_with_id(
                        request_id,
                        Command::Bash {
                            command,
                            exclude_from_context: exclude_from_context.then_some(true),
                        },
                    )
                })
                .await;
            this.update(cx, |s, cx| match result {
                Ok(response) if response.success => {
                    let data = response
                        .data_as::<pi_rpc::protocol::BashResult>()
                        .ok()
                        .flatten();
                    let output = data.as_ref().map(|data| {
                        let mut text = data.output.clone();
                        if data.truncated
                            && let Some(path) = &data.full_output_path
                        {
                            text.push_str(&format!("\n[truncated; full output: {path}]"));
                        }
                        text
                    });
                    let error = data
                        .as_ref()
                        .filter(|data| data.cancelled)
                        .map(|_| "aborted".to_string());
                    s.finish_shell(&id, output, error, cx);
                }
                Ok(response) => {
                    s.finish_shell(&id, None, Some(response.error.unwrap_or_default()), cx)
                }
                Err(error) => s.finish_shell(&id, None, Some(error.to_string()), cx),
            })
            .ok();
        })
        .detach();
    }

    /// Abort a running shell command.
    pub fn abort_shell(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client() else { return };
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            let _ = cx
                .background_executor()
                .spawn(async move { client.request(Command::AbortBash) })
                .await;
            this.update(cx, |s, cx| {
                s.finish_shell(&id, None, Some("aborted".into()), cx);
            })
            .ok();
        })
        .detach();
    }

    /// Mark a shell row finished; `output` replaces streamed chunks when the
    /// final response carries the full result, and `error` explains an
    /// abnormal end.
    fn finish_shell(
        &mut self,
        id: &str,
        output: Option<String>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        for item in self.transcript.iter_mut().rev() {
            if let TranscriptItem::Shell {
                id: row_id,
                output: row_output,
                running,
                ..
            } = item
                && row_id == id
                && *running
            {
                if let Some(output) = output {
                    *row_output = output;
                }
                if let Some(error) = error {
                    row_output.push_str(&format!("\n[{error}]"));
                }
                *running = false;
                break;
            }
        }
        cx.notify();
    }

    /// Export the open session to the HTML file pi picks, then reveal it in
    /// the file manager. pi decides the output path when none is given.
    pub fn export_html(&mut self, cx: &mut Context<Self>) {
        if self.conn != Conn::Live {
            return;
        }
        let Some(client) = self.client() else { return };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::ExportHtml { output_path: None }) })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(response) if response.success => {
                        let path = response
                            .data
                            .as_ref()
                            .and_then(|data| data.get("path"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string);
                        match path {
                            Some(path) => {
                                s.push_notice(
                                    NoticeKind::Info,
                                    i18n::t_arg(cx, "export_html_done", "path", &path).to_string(),
                                );
                                reveal_in_folder(std::path::Path::new(&path));
                            }
                            None => s.push_notice(
                                NoticeKind::Warn,
                                i18n::t(cx, "export_html_no_path").to_string(),
                            ),
                        }
                    }
                    Ok(response) => s.push_notice(
                        NoticeKind::Error,
                        format!("export_html: {}", response.error.unwrap_or_default()),
                    ),
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Set how pi delivers queued messages: `all` flushes everything at
    /// once, `one_at_a_time` releases one per turn. `steering` picks which
    /// queue's mode to set.
    pub fn set_queue_delivery(
        &mut self,
        steering: bool,
        mode: pi_rpc::protocol::QueueMode,
        cx: &mut Context<Self>,
    ) {
        // `Unknown` came from a newer pi; echoing it back would send a
        // literal "unknown" mode.
        if matches!(mode, pi_rpc::protocol::QueueMode::Unknown) {
            return;
        }
        let (previous, set) = if steering {
            (self.steer_mode, Command::SetSteeringMode { mode })
        } else {
            (self.follow_up_mode, Command::SetFollowUpMode { mode })
        };
        if previous == Some(mode) {
            return;
        }
        let Some(client) = self.client() else { return };
        if steering {
            self.steer_mode = Some(mode);
        } else {
            self.follow_up_mode = Some(mode);
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(set) })
                .await;
            this.update(cx, |s, cx| {
                let failed = match &result {
                    Ok(response) => !response.success,
                    Err(_) => true,
                };
                if failed {
                    if steering {
                        s.steer_mode = previous;
                    } else {
                        s.follow_up_mode = previous;
                    }
                    let detail = match &result {
                        Ok(response) => response.error.clone().unwrap_or_default(),
                        Err(error) => error.to_string(),
                    };
                    s.push_notice(NoticeKind::Error, detail);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Flip pi's auto-compaction switch. Optimistic, like the model pick:
    /// a failed round trip restores the previous value.
    pub fn set_auto_compaction(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.auto_compaction == Some(enabled) {
            return;
        }
        let Some(client) = self.client() else { return };
        let previous = self.auto_compaction;
        self.auto_compaction = Some(enabled);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::SetAutoCompaction { enabled }) })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(response) if response.success => {}
                    Ok(response) => {
                        s.auto_compaction = previous;
                        s.push_notice(
                            NoticeKind::Error,
                            format!(
                                "set_auto_compaction: {}",
                                response.error.unwrap_or_default()
                            ),
                        );
                    }
                    Err(error) => {
                        s.auto_compaction = previous;
                        s.push_notice(NoticeKind::Error, error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Flip pi's auto-retry switch. Optimistic, like the compaction one; pi
    /// persists the pick into its own global settings, so it survives pido
    /// restarts. `get_state` does not carry the value, so there is nothing
    /// to re-sync from — the probe read is the baseline.
    pub fn set_auto_retry(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.auto_retry == Some(enabled) {
            return;
        }
        let Some(client) = self.client() else { return };
        let previous = self.auto_retry;
        self.auto_retry = Some(enabled);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::SetAutoRetry { enabled }) })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(response) if response.success => {}
                    Ok(response) => {
                        s.auto_retry = previous;
                        s.push_notice(
                            NoticeKind::Error,
                            format!("set_auto_retry: {}", response.error.unwrap_or_default()),
                        );
                    }
                    Err(error) => {
                        s.auto_retry = previous;
                        s.push_notice(NoticeKind::Error, error.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Cancel the retry pi is waiting out: the backoff stops and the run
    /// ends with its error. Optimistically drop the status line; pi's
    /// `auto_retry_end` event lands as the final notice.
    pub fn abort_retry(&mut self, cx: &mut Context<Self>) {
        if !self.retrying {
            return;
        }
        let Some(client) = self.client() else { return };
        self.retrying = false;
        self.remove_notice_key("retrying");
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::AbortRetry) })
                .await;
            this.update(cx, |s, cx| {
                if let Ok(response) = result
                    && !response.success
                {
                    s.push_notice(
                        NoticeKind::Error,
                        format!("abort_retry: {}", response.error.unwrap_or_default()),
                    );
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Run a command in the background and surface failures as notices.
    fn check_command(&self, command: Command, label: &str, cx: &Context<Self>) {
        let Some(client) = self.client() else { return };
        let label = label.to_string();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(command) })
                .await;
            this.update(cx, |s, cx| {
                match result {
                    Ok(response) if response.success => {}
                    Ok(response) => {
                        s.push_notice(
                            NoticeKind::Error,
                            format!("{label}: {}", response.error.unwrap_or_default()),
                        );
                    }
                    Err(error) => s.push_notice(NoticeKind::Error, error.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Refresh model/thinking/name from a `get_state` round trip.
    fn query_state(&self, cx: &Context<Self>) {
        let Some(client) = self.client() else { return };
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::GetState) })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                if let Ok(Ok(Some(payload))) = result.map(|r| r.data_as::<SessionState>()) {
                    s.current_model = payload.model;
                    s.thinking_level = payload.thinking_level;
                    s.session_name = payload.session_name;
                    s.session_id = payload.session_id;
                    s.auto_compaction = Some(payload.auto_compaction_enabled);
                    s.steer_mode = payload.steering_mode;
                    s.follow_up_mode = payload.follow_up_mode;
                    let file = payload.session_file;
                    s.remember_session_file(file.as_deref());
                    // `new_chat` waits for this round trip to learn the file
                    // path pi allocated for the fresh session.
                    if s.awaiting_new_session_file {
                        s.awaiting_new_session_file = false;
                        s.draft_session_file = file;
                    }
                    s.sidebar_rows = s.sidebar_rows_now();
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Refresh thinking levels for the current model.
    fn refresh_thinking_levels(&self, cx: &Context<Self>) {
        let Some(client) = self.client() else { return };
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::GetAvailableThinkingLevels) })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                if let Ok(Ok(Some(payload))) =
                    result.map(|r| r.data_as::<pi_rpc::protocol::AvailableThinkingLevels>())
                {
                    s.thinking_levels = payload.levels;
                    s.thinking_levels
                        .retain(|level| *level != ThinkingLevel::Unknown);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Refresh session stats after a run settles.
    fn refresh_stats(&self, cx: &Context<Self>) {
        let Some(client) = self.client() else { return };
        let generation = self.session_gen;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { client.request(Command::GetSessionStats) })
                .await;
            this.update(cx, |s, cx| {
                if s.session_gen != generation {
                    return;
                }
                if let Ok(Ok(Some(payload))) =
                    result.map(|r| r.data_as::<pi_rpc::protocol::SessionStats>())
                {
                    s.stats = Some(payload);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Dismiss one banner, addressed by its position in the rendered stack.
    pub fn dismiss_notice(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(index) = self.notices.iter().position(|notice| notice.id == id) {
            self.notices.remove(index);
            cx.notify();
        }
    }

    pub fn push_notice(&mut self, kind: NoticeKind, text: String) {
        // Plain notices are keyed by their text, so repeating the same line
        // replaces it rather than stacking.
        let key = text.clone();
        self.push_notice_keyed(&key, kind, text);
    }

    /// Push or update a notice under a stable key. Transient status lines
    /// (retrying, compacting) use a fixed key so each attempt replaces the
    /// previous one.
    pub fn push_notice_keyed(&mut self, key: &str, kind: NoticeKind, text: String) {
        log::info!("notice [{key}]: {text}");
        if let Some(notice) = self.notices.iter_mut().find(|notice| notice.key == key) {
            notice.kind = kind;
            notice.text = text;
            return;
        }
        let id = self.next_notice_id;
        self.next_notice_id = self.next_notice_id.wrapping_add(1);
        self.notices.push_back(Notice {
            id,
            key: key.to_string(),
            kind,
            text,
        });
        while self.notices.len() > 5 {
            self.notices.pop_front();
        }
    }

    /// Remove a transient banner once its operation ends.
    fn remove_notice_key(&mut self, key: &str) {
        self.notices.retain(|notice| notice.key != key);
    }

    // -- event reduction ----------------------------------------------------

    /// Fold one client event into the state. Runs on the main thread.
    fn on_client_event(&mut self, event: ClientEvent, cx: &mut Context<Self>) {
        match event {
            ClientEvent::Record(record) => self.on_record(record, cx),
            ClientEvent::Disconnected(reason) => {
                log::warn!(
                    "state: client disconnected ({reason:?}), conn was {:?}",
                    self.conn
                );
                // No AgentSettled will ever arrive: freeze any half-streamed
                // view so its timer and live indicators stop.
                self.finalize_open_views();
                if self.conn != Conn::Live {
                    // A crash during startup or teardown: nothing to recover.
                    return;
                }
                // pi died on its own: hold the transcript on screen and
                // relaunch it for the same session, backing off per attempt.
                let mut message = format!("{reason:?}");
                if let Some(tail) = self.client.as_ref().map(PiClient::last_stderr)
                    && !tail.is_empty()
                {
                    message.push('\n');
                    message.push_str(&tail);
                }
                self.last_error = message.clone();
                self.conn = Conn::Reconnecting { attempt: 0 };
                self.streaming = false;
                let cwd = self.cwd.clone().unwrap_or_default();
                if !cwd.is_dir() {
                    self.conn = Conn::Dead(message);
                    cx.notify();
                    return;
                }
                self.recovering = Some(Recovery {
                    cwd,
                    session: self.session_file.clone(),
                    args: extra_args(),
                    attempt: 0,
                });
                let notice = i18n::t_arg(cx, "reconnecting", "n", "1").to_string();
                self.push_notice(NoticeKind::Warn, notice);
                self.schedule_reconnect(cx);
            }
        }
    }

    /// Mark every unfinished assistant view as finished and freeze its
    /// thinking duration. Called on settle and on disconnect.
    fn finalize_open_views(&mut self) {
        for item in &mut self.transcript {
            match item {
                TranscriptItem::Assistant(view) if !view.finished => {
                    view.finished = true;
                    view.live_text = None;
                    view.live_thinking = None;
                    if view.took.is_none() {
                        view.took = Some(view.started.elapsed());
                    }
                }
                // A tool whose result never arrives (abort, crash) must not
                // leave a spinner running forever.
                TranscriptItem::Tool(card) if card.running => {
                    card.running = false;
                    card.failed = true;
                    card.took = Some(card.started.elapsed());
                }
                _ => {}
            }
        }
        self.open_view_ix = None;
    }

    fn on_record(&mut self, record: RpcRecord, cx: &mut Context<Self>) {
        match record {
            RpcRecord::Response(response) => self.on_unmatched_response(response),
            RpcRecord::ExtensionUiRequest(request) => {
                if request.method.is_dialog() {
                    // The extension blocks until we answer (or its own
                    // timeout fires). Show the native dialog; a client-side
                    // timer mirrors pi's timeout so a stale dialog cannot
                    // sit forever after pi has already moved on.
                    log::info!(
                        "state: extension dialog {} ({:?})",
                        request.id,
                        request.method
                    );
                    if let Some(timeout) = request.timeout {
                        let id = request.id.clone();
                        cx.spawn(async move |this, cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(timeout))
                                .await;
                            this.update(cx, |s, cx| s.expire_dialog(&id, cx)).ok();
                        })
                        .detach();
                    }
                    self.pending_dialog = Some(request.clone());
                    cx.notify();
                } else if request.method == pi_rpc::protocol::ExtensionUiMethod::SetEditorText {
                    // The extension wants its text in the composer; the root
                    // view drains this channel into the draft field.
                    if let Some(text) = request.text {
                        self.pending_composer_text = Some(text);
                    }
                    cx.notify();
                } else {
                    let text = request
                        .message
                        .or(request.title)
                        .unwrap_or_else(|| i18n::t(cx, "extension_notify").to_string());
                    self.push_notice(NoticeKind::Warn, text);
                }
            }
            RpcRecord::Event(event) => self.on_event(event, cx),
            RpcRecord::Unknown { record_type, raw } => {
                log::debug!("unknown record {record_type}: {raw}");
            }
        }
    }

    /// Responses nobody awaited, such as `parse` errors without an id.
    fn on_unmatched_response(&mut self, response: Response) {
        if !response.success {
            let text = format!(
                "{}: {}",
                response.command,
                response.error.unwrap_or_default()
            );
            self.push_notice(NoticeKind::Error, text);
        }
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::AgentStart => {
                self.streaming = true;
            }
            Event::AgentSettled { aborted } => {
                self.streaming = false;
                self.finish_running_turn();
                self.pending_steers.clear();
                self.pending_follow_ups.clear();
                self.queued_steers.clear();
                self.queued_follow_ups.clear();
                // Any assistant view still live is finished now.
                self.finalize_open_views();
                if aborted {
                    self.push_notice(NoticeKind::Warn, i18n::t(cx, "aborted").to_string());
                }
                // The first message creates the session file; refresh so it
                // becomes the persisted resume target.
                self.query_state(cx);
                self.refresh_stats(cx);
                self.refresh_sessions(cx);
            }
            Event::MessageStart { message } => {
                // pi also emits message_start for user prompts, steering
                // messages, tool results and custom messages. Only an
                // assistant message may open a transcript view.
                if opens_assistant_view(&message) {
                    self.transcript.push(TranscriptItem::Assistant(Box::new(
                        AssistantView::streaming(),
                    )));
                    self.open_view_ix = Some(self.transcript.len() - 1);
                }
            }
            Event::MessageUpdate {
                usage,
                assistant_message_event,
            } => {
                self.apply_delta(assistant_message_event, usage);
            }
            Event::MessageEnd { message } => {
                if let AgentMessage::Assistant(assistant) = &message {
                    let view = AssistantView::from_message(assistant);
                    // Replace the streaming view this message grew in, or
                    // append when none is open (e.g. restored history).
                    match self
                        .transcript
                        .iter_mut()
                        .rev()
                        .find(|item| matches!(item, TranscriptItem::Assistant(v) if !v.finished))
                    {
                        Some(TranscriptItem::Assistant(existing)) => {
                            // Keep a duration already frozen at ThinkingEnd;
                            // otherwise measure from the view's start.
                            let took = existing.took.or_else(|| Some(existing.started.elapsed()));
                            **existing = view;
                            existing.took = took;
                        }
                        _ => self
                            .transcript
                            .push(TranscriptItem::Assistant(Box::new(view))),
                    }
                    // Tool calls embedded in the finished message become
                    // cards if execution events have not made them already.
                    for block in &assistant.content {
                        if let pi_rpc::protocol::AssistantContent::ToolCall(call) = block {
                            self.ensure_tool_card(
                                call.id.clone(),
                                call.name.clone(),
                                Some(&call.arguments),
                            );
                        }
                    }
                    self.open_view_ix = None;
                }
            }
            Event::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                let card =
                    self.ensure_tool_card(tool_call_id.clone(), tool_name.clone(), args.as_ref());
                card.running = true;
                card.started = Instant::now();
                // A write's content is only in its arguments; by the time its
                // result arrives the old file is gone, so keep them here.
                if tool_name == "write"
                    && let Some((path, content)) = write_args(args.as_ref())
                {
                    self.pending_writes
                        .insert(tool_call_id.clone(), PendingWrite { path, content });
                }
            }
            Event::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            } => {
                if let Some(card) = self.tool_card_mut(&tool_call_id)
                    && let Some(partial) = partial_result
                {
                    // Updates carry accumulated output; replace.
                    card.result = Some(truncate_for_display(&partial.text(), 2000).into());
                }
            }
            Event::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                is_error,
                result,
            } => {
                // The result can beat the assistant message_end that would
                // create the card (or arrive after history was rebuilt).
                // Create it here rather than dropping the payload.
                let card = self.ensure_tool_card(tool_call_id.clone(), tool_name.clone(), None);
                card.running = false;
                card.failed = is_error;
                card.took = Some(card.started.elapsed());
                if let Some(result) = result.as_ref() {
                    card.result = Some(truncate_for_display(&result.text(), 2000).into());
                    card.images = tool_images(&result.content);
                }
                if is_error {
                    self.pending_writes.remove(&tool_call_id);
                } else if tool_name == "edit" {
                    let patch = result
                        .as_ref()
                        .and_then(|result| result.details.as_ref())
                        .and_then(|details| details.get("patch"))
                        .and_then(|patch| patch.as_str());
                    match patch {
                        Some(patch) => self.record_patch(patch),
                        None => log::debug!("edit result without a patch"),
                    }
                } else if tool_name == "write"
                    && let Some(write) = self.pending_writes.remove(&tool_call_id)
                {
                    self.record_write(&write.path, &write.content);
                }
            }
            Event::CompactionStart { .. } => {
                // A banner that a run is briefly paused for compaction; the
                // end event replaces it with the result.
                self.push_notice_keyed(
                    "compacting",
                    NoticeKind::Info,
                    i18n::t(cx, "compacting").to_string(),
                );
            }
            Event::CompactionEnd {
                aborted,
                result,
                error_message,
                ..
            } => {
                self.remove_notice_key("compacting");
                if aborted {
                    self.push_notice(
                        NoticeKind::Warn,
                        i18n::t(cx, "context_compacted_aborted").to_string(),
                    );
                } else if let Some(result) = &result {
                    let text = match compaction_tokens(result) {
                        Some((before, after)) => i18n::t_arg(
                            cx,
                            "context_compacted_range",
                            "range",
                            &format!(
                                "{} → {} tok",
                                compact_tokens_label(before),
                                compact_tokens_label(after)
                            ),
                        )
                        .to_string(),
                        None => i18n::t(cx, "context_compacted").to_string(),
                    };
                    self.push_notice(NoticeKind::Info, text);
                } else {
                    let detail = error_message
                        .unwrap_or_else(|| i18n::t(cx, "context_compacted_failed").to_string());
                    self.push_notice(NoticeKind::Error, detail);
                }
            }
            Event::AutoRetryStart {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
                ..
            } => {
                let detail = error_message.as_deref().unwrap_or_default();
                let text = i18n::t_arg(
                    cx,
                    "retrying_detail",
                    "n",
                    &format!("{attempt}/{max_attempts}"),
                )
                .replace("{delay}", &format!("{}s", delay_ms / 1000))
                .replace("{e}", detail);
                self.push_notice_keyed("retrying", NoticeKind::Warn, text);
                self.retrying = true;
            }
            Event::AutoRetryEnd {
                success,
                final_error,
                ..
            } => {
                self.remove_notice_key("retrying");
                self.retrying = false;
                if success {
                    self.push_notice(NoticeKind::Info, i18n::t(cx, "retry_succeeded").to_string());
                } else {
                    let detail = final_error
                        .unwrap_or_else(|| i18n::t(cx, "retry_failed_unknown").to_string());
                    self.push_notice(
                        NoticeKind::Error,
                        i18n::t_arg(cx, "retry_failed", "e", &detail).to_string(),
                    );
                }
            }
            Event::ExtensionError { error, .. } => {
                if let Some(error) = error {
                    self.push_notice(NoticeKind::Error, error);
                }
            }
            Event::SessionInfoChanged { name } => {
                // A rename made pi-side (slash command or extension) must
                // reach the header and the sidebar, not just this client.
                self.session_name = name.clone();
                if let (Some(name), Some(file)) = (&name, &self.session_file) {
                    patch_session_title(&mut self.sidebar_rows, file, name);
                }
                self.refresh_sessions(cx);
            }
            Event::ThinkingLevelChanged { level } => {
                if self.thinking_level != Some(level) {
                    self.thinking_level = Some(level);
                }
            }
            // Declared so it parses. pi 1.8's `pi.appendUsage()` rides this
            // event (subagent and cache-warm usage live outside messages and
            // can land when no run settles afterwards), so pull the stats it
            // feeds instead of waiting for the next turn.
            Event::EntryAppended => self.refresh_stats(cx),
            Event::QueueUpdate {
                steering,
                follow_up,
            } => {
                self.pending_steers = steering.clone();
                self.queued_steers = steering.into_iter().map(Into::into).collect();
                self.queued_follow_ups = follow_up.into_iter().map(Into::into).collect();
            }
            Event::BashExecutionUpdate { id, delta } => {
                if let Some(id) = id
                    && let Some(TranscriptItem::Shell {
                        running, output, ..
                    }) = self
                        .transcript
                        .iter_mut()
                        .rev()
                        .find(|item| matches!(item, TranscriptItem::Shell { id: row_id, .. } if *row_id == id))
                    && *running
                {
                    output.push_str(&delta);
                }
            }
            other => {
                log::debug!("event not shown in MVP UI: {:?}", other);
            }
        }
    }

    /// Append one streaming delta to the open assistant view.
    /// The assistant view currently receiving deltas, cached by index so a
    /// stream does not scan the whole transcript for each chunk.
    fn open_assistant_mut(&mut self) -> Option<&mut AssistantView> {
        let cached = self.open_view_ix.filter(|index| {
            matches!(
                self.transcript.get(*index),
                Some(TranscriptItem::Assistant(view)) if !view.finished
            )
        });
        let index = match cached {
            Some(index) => index,
            None => {
                let index = self.transcript.iter().rposition(
                    |item| matches!(item, TranscriptItem::Assistant(view) if !view.finished),
                )?;
                self.open_view_ix = Some(index);
                index
            }
        };
        match self.transcript.get_mut(index) {
            Some(TranscriptItem::Assistant(view)) => Some(view),
            _ => None,
        }
    }

    fn apply_delta(
        &mut self,
        delta: AssistantMessageEvent,
        usage: Option<pi_rpc::protocol::Usage>,
    ) {
        let mut tool_call_end = None;
        {
            let Some(view) = self.open_assistant_mut() else {
                // Delta without an open view (should not happen in RPC mode).
                log::debug!("dropping delta with no open assistant view: {delta:?}");
                return;
            };
            match delta {
                AssistantMessageEvent::TextStart { content_index } => {
                    view.live_text = Some(content_index);
                    view.text_blocks.entry(content_index).or_default();
                }
                AssistantMessageEvent::TextDelta {
                    content_index,
                    delta,
                } => {
                    view.live_text = Some(content_index);
                    view.text_blocks
                        .entry(content_index)
                        .or_default()
                        .push_str(&delta);
                }
                AssistantMessageEvent::TextEnd {
                    content_index,
                    content,
                } => {
                    view.text_blocks.insert(content_index, content);
                    if view.live_text == Some(content_index) {
                        view.live_text = None;
                    }
                }
                AssistantMessageEvent::ThinkingStart { content_index } => {
                    view.live_thinking = Some(content_index);
                    view.thinking_blocks.entry(content_index).or_default();
                }
                AssistantMessageEvent::ThinkingDelta {
                    content_index,
                    delta,
                } => {
                    view.live_thinking = Some(content_index);
                    view.thinking_blocks
                        .entry(content_index)
                        .or_default()
                        .push_str(&delta);
                }
                AssistantMessageEvent::ThinkingEnd { content_index } => {
                    if view.live_thinking == Some(content_index) {
                        view.live_thinking = None;
                    }
                    // Freeze the thinking duration here: the header switches from
                    // the live indicator to a static value at exactly this point.
                    if view.took.is_none() {
                        view.took = Some(view.started.elapsed());
                    }
                }
                AssistantMessageEvent::ToolCallStart {
                    id,
                    tool_name,
                    content_index,
                    ..
                } => {
                    // Reserve the slot so later deltas for other content indexes
                    // still land in this view; the card appears on execution.
                    log::debug!(
                        "tool call {id} ({tool_name}) announced at {content_index}; awaiting execution"
                    );
                }
                AssistantMessageEvent::ToolCallDelta {
                    content_index,
                    delta,
                } => {
                    log::debug!(
                        "tool call args delta at {content_index}: {} bytes",
                        delta.len()
                    );
                }
                AssistantMessageEvent::ToolCallEnd { tool_call, .. } => {
                    tool_call_end = Some(tool_call);
                }
                // A delta from a newer pi. The final message_end remains
                // authoritative, so ignoring it is safe.
                AssistantMessageEvent::Unknown => {}
            }
        }
        if let Some(tool_call) = tool_call_end {
            self.ensure_tool_card(tool_call.id, tool_call.name, Some(&tool_call.arguments));
        }
        if let Some(latest) = usage.and_then(|usage| usage.total_tokens)
            && let Some(view) = self.open_assistant_mut()
        {
            view.live_tokens = Some(latest);
        }
    }

    /// Find a tool card by call id, or create one just before the first
    /// assistant view that follows it.
    fn ensure_tool_card(
        &mut self,
        call_id: String,
        name: String,
        args: Option<&serde_json::Value>,
    ) -> &mut ToolView {
        if let Some(index) = self
            .transcript
            .iter()
            .position(|item| matches!(item, TranscriptItem::Tool(card) if card.call_id == call_id))
        {
            let card = match &mut self.transcript[index] {
                TranscriptItem::Tool(card) => card,
                _ => unreachable!("position() matched a Tool"),
            };
            if card.args.is_none() {
                card.args = args.map(|value| pretty_json(value).into());
            }
            return card;
        }
        // Insert after the last transcript item that is not a notice.
        let insert_at = self
            .transcript
            .iter()
            .rposition(|item| !matches!(item, TranscriptItem::Notice { .. }))
            .map_or(0, |i| i + 1);
        self.open_view_ix = None;
        self.transcript.insert(
            insert_at,
            TranscriptItem::Tool(ToolView {
                call_id: call_id.clone(),
                name,
                args: args.map(|value| pretty_json(value).into()),
                running: false,
                failed: false,
                result: None,
                images: Vec::new(),
                started: Instant::now(),
                took: None,
            }),
        );
        match self
            .transcript
            .iter_mut()
            .find(|item| matches!(item, TranscriptItem::Tool(card) if card.call_id == call_id))
        {
            Some(TranscriptItem::Tool(card)) => card,
            _ => unreachable!("just inserted the card"),
        }
    }

    fn tool_card_mut(&mut self, call_id: &str) -> Option<&mut ToolView> {
        self.transcript
            .iter_mut()
            .rev()
            .find_map(|item| match item {
                TranscriptItem::Tool(card) if card.call_id == call_id => Some(card),
                _ => None,
            })
    }

    /// Rebuild the transcript from `get_entries` payload.
    /// Rebuild the transcript from session entries. `compacted_label` and
    /// `branch_label` are the localized texts for compaction and
    /// branch-summary seams; `cx` is only needed by the caller that renders
    /// them.
    fn load_entries(
        &mut self,
        entries: &[SessionEntry],
        leaf_id: Option<&str>,
        compacted_label: &str,
        branch_label: &str,
    ) {
        self.transcript.clear();
        self.expanded_turns.clear();
        self.open_view_ix = None;
        self.turn_running = false;
        self.clear_changes();

        // `write` calls carry their content in the call itself; the result
        // that follows only confirms it.
        let mut calls: HashMap<String, pi_rpc::protocol::ToolCall> = HashMap::new();
        let branch = active_branch(entries, leaf_id);
        for (i, entry) in branch.iter().enumerate() {
            let Some(message) = &entry.message else {
                // Compaction and branch-summary entries mark where older
                // context was folded away; keep the markers so the restored
                // transcript shows the seams.
                if entry.entry_type == "compaction" || entry.entry_type == "branch_summary" {
                    let label = if entry.entry_type == "compaction" {
                        compacted_label
                    } else {
                        branch_label
                    };
                    let text = match entry.summary.as_deref() {
                        Some(summary) => {
                            format!("{label} — {}", truncate_for_display(summary, 160))
                        }
                        None => label.to_string(),
                    };
                    self.transcript.push(TranscriptItem::Notice {
                        kind: NoticeKind::Info,
                        text,
                    });
                }
                continue;
            };
            match message {
                AgentMessage::User(user) => {
                    let text = user.text();
                    let images = user_images(user);
                    if !text.is_empty() || !images.is_empty() {
                        // Every turn gets its status line, live ones included:
                        // the duration comes from pi's entry timestamps, so a
                        // restored turn folds and reads like a finished run.
                        let started = unix_secs(user.timestamp);
                        let end = branch[i + 1..]
                            .iter()
                            .take_while(|later| {
                                !matches!(&later.message, Some(AgentMessage::User(_)))
                            })
                            .filter_map(|later| {
                                later
                                    .message
                                    .as_ref()
                                    .and_then(|m| m.timestamp())
                                    .and_then(unix_secs)
                            })
                            .last();
                        let took = match (started, end) {
                            (Some(from), Some(to)) if to >= from => {
                                Some(Duration::from_secs((to - from) as u64))
                            }
                            // Timestamps missing: a finished turn of unknown
                            // length, foldable all the same.
                            _ => Some(Duration::ZERO),
                        };
                        self.transcript.push(TranscriptItem::User {
                            text: text.into(),
                            time: unix_secs(user.timestamp),
                            images,
                        });
                        self.transcript.push(TranscriptItem::Turn {
                            started: Instant::now(),
                            took,
                        });
                    }
                }
                AgentMessage::Assistant(assistant) => {
                    let mut view = AssistantView::from_message(assistant);
                    view.took = None;
                    self.transcript
                        .push(TranscriptItem::Assistant(Box::new(view)));
                    // Cards follow the message in both live and restored
                    // transcripts, so ordering stays consistent.
                    for block in &assistant.content {
                        if let pi_rpc::protocol::AssistantContent::ToolCall(call) = block {
                            self.ensure_tool_card(
                                call.id.clone(),
                                call.name.clone(),
                                Some(&call.arguments),
                            );
                            calls.insert(call.id.clone(), call.clone());
                        }
                    }
                }
                AgentMessage::ToolResult(result) => {
                    let text = result.text();
                    let images = tool_images(&result.content);
                    if let Some(card) = self.tool_card_mut(&result.tool_call_id) {
                        card.running = false;
                        card.failed = result.is_error;
                        card.result = Some(truncate_for_display(&text, 2000).into());
                        card.images = images;
                    } else {
                        self.transcript.push(TranscriptItem::Tool(ToolView {
                            call_id: result.tool_call_id.clone(),
                            name: result.tool_name.clone(),
                            args: None,
                            running: false,
                            failed: result.is_error,
                            result: Some(truncate_for_display(&text, 2000).into()),
                            images,
                            started: Instant::now(),
                            took: None,
                        }));
                    }
                    if !result.is_error {
                        self.record_history_change(result, &calls);
                    }
                }
                AgentMessage::BashExecution(bash) => {
                    self.transcript.push(TranscriptItem::Notice {
                        kind: NoticeKind::Info,
                        text: format!("$ {}", bash.command),
                    });
                }
                // The system-prompt snapshot and unknown roles are internal
                // bookkeeping: restored, but not part of the conversation.
                AgentMessage::System(_) | AgentMessage::Unknown => {}
            }
        }
        // The rebuild is deterministic and append-only, so the persisted
        // turn indices line up again — reopen what the user had open.
        self.restore_expanded_turns();
    }
}

/// The kind of a transcript row, for the find bar's context line.
pub(crate) enum RowKind {
    User,
    Assistant,
    Tool,
    Notice,
    Shell,
}

/// What a match on row `ix` is, and the text around it — the find bar shows
/// this so a jump to a long row is recognizable before it lands.
pub(crate) fn row_context(items: &[TranscriptItem], ix: usize) -> Option<(RowKind, String)> {
    let (kind, text) = match items.get(ix)? {
        TranscriptItem::User { text, .. } => (RowKind::User, text.to_string()),
        TranscriptItem::Assistant(view) => (RowKind::Assistant, view.text().to_string()),
        TranscriptItem::Tool(card) => (
            RowKind::Tool,
            format!(
                "{} {}",
                card.name,
                card.result.as_deref().unwrap_or_default()
            ),
        ),
        TranscriptItem::Notice { text, .. } => (RowKind::Notice, text.to_string()),
        TranscriptItem::Shell {
            command, output, ..
        } => (RowKind::Shell, format!("{command} {output}")),
        TranscriptItem::Turn { .. } => return None,
    };
    let flat = text.replace('\n', " ");
    let trimmed = flat.trim();
    Some((
        kind,
        trimmed.chars().take(60).collect::<String>().to_string(),
    ))
}

/// The transcript rows whose visible text contains `query`, case-
/// insensitively — user prompts, assistant text, tool cards (name and
/// result) and notices. Status lines carry nothing to find.
pub(crate) fn find_matches(items: &[TranscriptItem], query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            let haystack = match item {
                TranscriptItem::User { text, .. } => text.to_string(),
                TranscriptItem::Assistant(view) => view.text().to_string(),
                TranscriptItem::Tool(card) => {
                    format!(
                        "{} {}",
                        card.name,
                        card.result.as_deref().unwrap_or_default()
                    )
                }
                TranscriptItem::Shell {
                    command, output, ..
                } => format!("{command} {output}"),
                TranscriptItem::Notice { text, .. } => text.to_string(),
                TranscriptItem::Turn { .. } => String::new(),
            };
            haystack.to_lowercase().contains(&needle)
        })
        .map(|(ix, _)| ix)
        .collect()
}

/// Byte ranges of every case-insensitive occurrence of `needle` in
/// `haystack`, on `haystack`'s own byte offsets — offsets never map
/// through `to_lowercase`, whose folding can change byte lengths
/// (multi-char folds simply do not match here).
pub(crate) fn match_ranges(haystack: &str, needle: &str) -> Vec<std::ops::Range<usize>> {
    let needle: Vec<char> = needle.chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = haystack.char_indices().collect();
    let mut ranges = Vec::new();
    if chars.len() < needle.len() {
        return ranges;
    }
    'window: for start in 0..=chars.len() - needle.len() {
        for (offset, (_, hit)) in chars[start..start + needle.len()].iter().enumerate() {
            if !fold_eq(*hit, needle[offset]) {
                continue 'window;
            }
        }
        let end = chars
            .get(start + needle.len())
            .map_or(haystack.len(), |(byte, _)| *byte);
        ranges.push(chars[start].0..end);
    }
    ranges
}

fn fold_eq(a: char, b: char) -> bool {
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

/// Clone the parsed blocks and mark every case-insensitive occurrence of
/// `query` inside paragraph-style inline text, so the current find hit
/// shows its words highlighted, not just its row bar. Ely renders
/// `Style::Mark` as a background run; fenced code draws through the
/// renderer's `.code` hook and is skipped.
pub(crate) fn highlighted_blocks(
    blocks: &std::rc::Rc<[ely_gpui_component::documents::MarkdownBlock]>,
    query: &str,
) -> std::rc::Rc<[ely_gpui_component::documents::MarkdownBlock]> {
    use ely_gpui_component::documents::MarkdownBlock;
    if query.is_empty() {
        return std::rc::Rc::clone(blocks);
    }
    let marked: Vec<MarkdownBlock> = blocks.iter().map(|node| mark_node(node, query)).collect();
    std::rc::Rc::from(marked.as_slice())
}

fn mark_node(
    node: &ely_gpui_component::documents::MarkdownBlock,
    query: &str,
) -> ely_gpui_component::documents::MarkdownBlock {
    use ely_gpui_component::documents::MarkdownBlock;
    match node {
        MarkdownBlock::Paragraph(inline) => MarkdownBlock::Paragraph(mark_inline(inline, query)),
        MarkdownBlock::Heading(level, inline) => {
            MarkdownBlock::Heading(*level, mark_inline(inline, query))
        }
        MarkdownBlock::Quote(children) => MarkdownBlock::Quote(
            children
                .iter()
                .map(|child| mark_node(child, query))
                .collect(),
        ),
        MarkdownBlock::List { start, items } => MarkdownBlock::List {
            start: *start,
            items: items
                .iter()
                .map(|(task, children)| {
                    (
                        *task,
                        children
                            .iter()
                            .map(|child| mark_node(child, query))
                            .collect(),
                    )
                })
                .collect(),
        },
        MarkdownBlock::Table { aligns, head, rows } => MarkdownBlock::Table {
            aligns: aligns.clone(),
            head: head
                .iter()
                .map(|cell| cell.iter().map(|child| mark_node(child, query)).collect())
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| cell.iter().map(|child| mark_node(child, query)).collect())
                        .collect()
                })
                .collect(),
        },
        MarkdownBlock::Footnote { label, body } => MarkdownBlock::Footnote {
            label: label.clone(),
            body: body.iter().map(|child| mark_node(child, query)).collect(),
        },
        other => other.clone(),
    }
}

fn mark_inline(
    inline: &ely_gpui_component::documents::Inline,
    query: &str,
) -> ely_gpui_component::documents::Inline {
    use ely_gpui_component::documents::Style;
    let mut marked = inline.clone();
    for range in match_ranges(&marked.text, query) {
        marked.styles.push((range, Style::Mark));
    }
    marked
}

/// Case-insensitive substring-or-subsequence match: `xs` matches "新会话"
/// (every character appears in order) and "extras", so a couple of letters
/// find an entry without a pinyin table. Subsequence hits rank after
/// substrings by the caller's ordering.
pub fn fuzzy_matches(label: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let label = label.to_lowercase();
    if label.contains(needle) {
        return true;
    }
    let mut chars = label.chars();
    needle
        .chars()
        .all(|needle_char| chars.any(|label_char| label_char == needle_char))
}

/// Wire name for a thinking level.
pub fn level_slug(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
        ThinkingLevel::Unknown => "unknown",
    }
}

/// The fork point of the row at `ix`: the text of the user prompt it hangs
/// from, and which occurrence of that text it is, so duplicate prompts land
/// on the right entry. Hovering a user prompt forks from itself; hovering an
/// assistant turn forks from the prompt that started it.
pub(crate) fn fork_point_for(items: &[TranscriptItem], ix: usize) -> Option<(String, usize)> {
    let row = items.get(ix)?;
    let (j, text) = match row {
        TranscriptItem::User { text, .. } => (ix, text.to_string()),
        TranscriptItem::Assistant(_) => {
            let mut at = None;
            for (j, item) in items[..ix].iter().enumerate().rev() {
                if let TranscriptItem::User { text, .. } = item {
                    at = Some((j, text.to_string()));
                    break;
                }
            }
            at?
        }
        _ => return None,
    };
    let occurrence = items[..j]
        .iter()
        .filter(|item| matches!(item, TranscriptItem::User { text: t, .. } if *t == text))
        .count();
    Some((text, occurrence))
}

/// Fold the user's added projects into the scan: a project without sessions
/// still gets its group, in the order the user added them.
fn merge_user_projects(mut groups: Vec<SessionGroup>, projects: &[String]) -> Vec<SessionGroup> {
    for project in projects {
        if !groups
            .iter()
            .any(|group| session_key(&group.cwd) == session_key(project))
        {
            groups.push(SessionGroup {
                cwd: project.clone(),
                sessions: Vec::new(),
            });
        }
    }
    groups
}

/// Whether the row at `ix` sits in a finished, still-folded turn: its tool
/// calls, notices and thinking are hidden until the turn is re-opened.
pub(crate) fn turn_folded_for(
    items: &[TranscriptItem],
    ix: usize,
    expanded: &std::collections::HashSet<u64>,
) -> bool {
    // The prompt and its status line always show; the fold starts under the
    // status line.
    match items.get(ix) {
        Some(TranscriptItem::User { .. }) | Some(TranscriptItem::Turn { .. }) => return false,
        _ => {}
    }
    for (j, item) in items[..ix.min(items.len())].iter().enumerate().rev() {
        match item {
            TranscriptItem::Turn { took, .. } => {
                return took.is_some() && !expanded.contains(&(j as u64));
            }
            // The row sits before any status line — nothing to fold it into.
            TranscriptItem::User { .. } => return false,
            _ => {}
        }
    }
    false
}

/// Only assistant message starts open a transcript view. Pi emits the same
/// event for user prompts/steering, tool results and custom messages.
fn opens_assistant_view(message: &Option<AgentMessage>) -> bool {
    matches!(message, Some(AgentMessage::Assistant(_)))
}

/// Whether a `new_session` / `switch_session` response was cancelled by an
/// extension's `session_before_switch` handler.
fn session_action_cancelled(response: &Response) -> bool {
    response
        .data
        .as_ref()
        .and_then(|data| data.get("cancelled"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// The before/after token counts a successful compaction reports, for the
/// banner. `estimatedTokensAfter` is pi's heuristic, not an exact count.
fn compaction_tokens(result: &serde_json::Value) -> Option<(u64, u64)> {
    let before = result.get("tokensBefore")?.as_u64()?;
    let after = result.get("estimatedTokensAfter")?.as_u64()?;
    Some((before, after))
}

/// Map a mime type to gpui's decoder. Every format [`sniff_image`] accepts
/// must round-trip here — bytes decoded as the wrong format render as nothing.
fn image_format(mime: &str) -> gpui::ImageFormat {
    let mime = mime.to_ascii_lowercase();
    if mime.contains("jpeg") || mime.contains("jpg") {
        gpui::ImageFormat::Jpeg
    } else if mime.contains("webp") {
        gpui::ImageFormat::Webp
    } else if mime.contains("gif") {
        gpui::ImageFormat::Gif
    } else if mime.contains("bmp") {
        gpui::ImageFormat::Bmp
    } else {
        gpui::ImageFormat::Png
    }
}

/// FNV-1a over the bytes: gpui's image cache keys on `Image::id`, so the id
/// must identify the content (the old per-card index collided across cards).
fn image_id(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn tool_images(blocks: &[pi_rpc::protocol::ToolResultBlock]) -> Vec<StoredImage> {
    blocks
        .iter()
        .filter_map(|block| match block {
            pi_rpc::protocol::ToolResultBlock::Image { data, mime_type } => {
                Some(StoredImage::from_base64(data, mime_type))
            }
            _ => None,
        })
        .collect()
}

fn user_images(message: &pi_rpc::protocol::UserMessage) -> Vec<UserImage> {
    let pi_rpc::protocol::UserContent::Blocks(blocks) = &message.content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| match block {
            pi_rpc::protocol::UserContentBlock::Image { data, mime_type } => Some(UserImage {
                name: String::new(),
                stored: StoredImage::from_base64(data, mime_type),
            }),
            _ => None,
        })
        .collect()
}

/// `1_234_567` → `1.2M`, `15_000` → `15.0k` — a compact label for the
/// compaction banner's token range.
fn compact_tokens_label(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Entries on the path from the root to `leaf_id`, in append order. Falls
/// back to every entry when the leaf is missing or the tree is malformed.
fn active_branch<'a>(entries: &'a [SessionEntry], leaf_id: Option<&str>) -> Vec<&'a SessionEntry> {
    let Some(leaf_id) = leaf_id else {
        return entries.iter().collect();
    };
    let by_id: HashMap<&str, &SessionEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut current = leaf_id;
    while let Some(entry) = by_id.get(current).copied() {
        if !seen.insert(current) {
            log::warn!("session tree has a cycle at {current}");
            break;
        }
        chain.push(entry);
        match entry.parent_id.as_deref() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    if chain.is_empty() {
        log::warn!("leaf {leaf_id} not found in {} entries", entries.len());
        return entries.iter().collect();
    }
    chain.reverse();
    chain
}

/// One drawn row of the session's branch tree: an entry, how far to indent
/// it, whether pi would run it, and how many branches grow from it.
#[derive(Debug, Clone)]
pub struct TreeRow {
    /// Indent for drawing: the number of **forked** ancestors, not the raw
    /// parent-chain length. A linear session stays one flush column — the
    /// chain is what the transcript already shows — and only real branches
    /// step right, which also keeps the depth bounded.
    pub depth: usize,
    pub entry: SessionEntry,
    pub on_active: bool,
    /// How many children this entry has; more than one draws a fork marker.
    pub children: usize,
}

/// Ids on the path from `leaf_id` to the root; everything when the leaf
/// is unknown, matching [`active_branch`]'s fallback. Iterative: a
/// linear session nests one branch per prompt, and the walk must not
/// care how long it is.
fn active_ids<'a>(
    by_id: &HashMap<&'a str, &'a SessionEntry>,
    leaf_id: Option<&'a str>,
    total: usize,
) -> HashSet<&'a str> {
    let Some(leaf_id) = leaf_id else {
        return by_id.keys().copied().collect();
    };
    let mut seen = HashSet::new();
    let mut current = leaf_id;
    while let Some(entry) = by_id.get(current).copied() {
        if !seen.insert(current) {
            log::warn!("session tree has a cycle at {current}");
            break;
        }
        match entry.parent_id.as_deref() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    if seen.is_empty() {
        log::warn!("leaf {leaf_id} not found in {total} entries");
        return by_id.keys().copied().collect();
    }
    seen
}

/// Flatten `get_tree`'s nested nodes into drawing order. Children keep
/// their wire order, which is insertion order; the walk is iterative so
/// a deep branch cannot exhaust the stack.
pub(crate) fn flatten_nodes(
    nodes: &[pi_rpc::protocol::TreeNode],
    leaf_id: Option<&str>,
) -> Vec<TreeRow> {
    let mut every: HashMap<&str, &SessionEntry> = HashMap::new();
    let mut stack: Vec<&pi_rpc::protocol::TreeNode> = nodes.iter().collect();
    while let Some(node) = stack.pop() {
        every.insert(node.entry.id.as_str(), &node.entry);
        stack.extend(node.children.iter());
    }
    let total = every.len();
    let active = active_ids(&every, leaf_id, total);
    let mut rows = Vec::new();
    let mut stack: Vec<(&pi_rpc::protocol::TreeNode, usize)> =
        nodes.iter().rev().map(|node| (node, 0)).collect();
    while let Some((node, depth)) = stack.pop() {
        // Children of a forked entry all step right one level; children of
        // a linear entry stay flush with it.
        let child_depth = depth + usize::from(node.children.len() > 1);
        rows.push(TreeRow {
            depth,
            entry: node.entry.clone(),
            on_active: active.contains(node.entry.id.as_str()),
            children: node.children.len(),
        });
        for child in node.children.iter().rev() {
            stack.push((child, child_depth));
        }
    }
    rows
}

/// Flatten a session file's append-order entries the same way. The file
/// carries no leaf marker, so its last entry is the leaf — pi appends
/// every new entry at the end, pointing at where it grew from.
pub(crate) fn flatten_entries(entries: &[SessionEntry]) -> Vec<TreeRow> {
    let ids: HashSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
    let mut children_of: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (ix, entry) in entries.iter().enumerate() {
        match entry.parent_id.as_deref() {
            Some(parent) if ids.contains(parent) => children_of.entry(parent).or_default().push(ix),
            _ => roots.push(ix),
        }
    }
    let by_id: HashMap<&str, &SessionEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let leaf = entries.last().map(|entry| entry.id.as_str());
    let active = active_ids(&by_id, leaf, entries.len());
    let mut rows = Vec::new();
    // (entry index, depth); reversed pushes keep siblings in file order.
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&ix| (ix, 0)).collect();
    while let Some((ix, depth)) = stack.pop() {
        let entry = &entries[ix];
        let kids = children_of
            .get(entry.id.as_str())
            .map(Vec::len)
            .unwrap_or(0);
        // A forked entry's children all step right; a linear chain's next
        // entry stays flush — the transcript already shows the chain.
        let child_depth = depth + usize::from(kids > 1);
        rows.push(TreeRow {
            depth,
            entry: entry.clone(),
            on_active: active.contains(entry.id.as_str()),
            children: kids,
        });
        if let Some(kid_ixs) = children_of.get(entry.id.as_str()) {
            for &kid in kid_ixs.iter().rev() {
                stack.push((kid, child_depth));
            }
        }
    }
    rows
}

/// Providers worth probing for onboarding: those in `auth.json` plus the
/// common env-var-backed ones. Only their names are read; credentials stay
/// with pi.
fn probe_providers() -> Vec<String> {
    let mut providers = vec![
        "deepseek".to_string(),
        "anthropic".to_string(),
        "openai".to_string(),
        "openrouter".to_string(),
        "google".to_string(),
    ];
    if let Some(home) = dirs::home_dir() {
        let path = home.join(".pi").join("agent").join("auth.json");
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(serde_json::Value::Object(map)) =
                serde_json::from_str::<serde_json::Value>(&text)
        {
            providers.extend(map.into_iter().map(|(provider, _)| provider));
        }
    }
    providers.sort();
    providers.dedup();
    providers
}

/// The candidate providers filtered down to the ones whose `pi auth check`
/// passes right now. Blocking (one pi process per provider) — run it on a
/// background executor; the settings window's refresh button does.
pub(crate) fn probe_ready_providers_blocking(
    pi_selection: &pi_rpc::client::PiSelection,
) -> Vec<String> {
    let providers = probe_providers();
    std::thread::scope(|scope| {
        let handles = providers
            .into_iter()
            .map(|provider| {
                let pi_selection = pi_selection.clone();
                scope.spawn(move || {
                    let ready =
                        pi_rpc::client::probe_auth(&provider, None, &pi_selection).unwrap_or(false);
                    (provider, ready)
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .filter_map(|(provider, ready)| ready.then_some(provider))
            .collect()
    })
}

/// Pretty-print JSON arguments for the tool card.
fn pretty_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(_) | serde_json::Value::Array(_) => {
            serde_json::to_string_pretty(value).unwrap_or_default()
        }
        other => other.to_string(),
    }
}

/// Keep display text within a sane bound; a full log can be huge.
fn truncate_for_display(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!("{truncated}\n…")
}

/// Project-relative file paths for `@` mentions.
///
/// A cheap index rather than a git-aware one: skips the directories nearly
/// every project wants ignored, caps depth and count so a huge tree cannot
/// stall startup.
fn workspace_files(root: &std::path::Path) -> Vec<String> {
    const SKIP: &[&str] = &[
        ".git",
        "node_modules",
        "target",
        "dist",
        "build",
        "out",
        ".venv",
        "venv",
        "__pycache__",
        ".next",
        ".nuxt",
        ".cache",
        ".idea",
        ".vscode",
        "vendor",
        ".gradle",
        ".dart_tool",
        "Pods",
    ];
    const MAX_FILES: usize = 3000;
    const MAX_DEPTH: usize = 6;

    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DEPTH || files.len() >= MAX_FILES {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if !SKIP.contains(&name.as_str()) && !name.starts_with('.') {
                    stack.push((path, depth + 1));
                }
            } else if let Ok(relative) = path.strip_prefix(root) {
                files.push(relative.to_string_lossy().replace(char::from(92), "/"));
                if files.len() >= MAX_FILES {
                    break;
                }
            }
        }
    }
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, parent: Option<&str>) -> SessionEntry {
        SessionEntry {
            entry_type: "message".into(),
            id: id.into(),
            parent_id: parent.map(str::to_string),
            timestamp: None,
            message: None,
            summary: None,
        }
    }

    #[test]
    fn only_assistant_message_starts_open_a_view() {
        let user = AgentMessage::User(pi_rpc::protocol::UserMessage {
            content: pi_rpc::protocol::UserContent::Text("hi".into()),
            timestamp: 1.0,
            attachments: None,
        });
        let tool = AgentMessage::ToolResult(pi_rpc::protocol::ToolResultMessage {
            tool_call_id: "call-1".into(),
            tool_name: "bash".into(),
            content: Vec::new(),
            details: None,
            usage: None,
            is_error: false,
            timestamp: 2.0,
        });
        let assistant = AgentMessage::Assistant(pi_rpc::protocol::AssistantMessage {
            content: Vec::new(),
            api: None,
            provider: None,
            model: None,
            usage: None,
            stop_reason: None,
            error_message: None,
            timestamp: 3.0,
        });

        assert!(!opens_assistant_view(&Some(user)));
        assert!(!opens_assistant_view(&Some(tool)));
        assert!(!opens_assistant_view(&None));
        assert!(opens_assistant_view(&Some(assistant)));
    }

    #[test]
    fn active_branch_follows_parents_and_skips_abandoned_entries() {
        let entries = vec![
            entry("root", None),
            entry("a", Some("root")),
            entry("b", Some("a")),
            entry("abandoned", Some("root")),
        ];
        let ids = active_branch(&entries, Some("b"))
            .into_iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["root", "a", "b"]);
    }

    #[test]
    fn active_branch_falls_back_when_leaf_is_unknown() {
        let entries = vec![entry("root", None), entry("a", Some("root"))];
        assert_eq!(active_branch(&entries, Some("missing")).len(), 2);
        assert_eq!(active_branch(&entries, None).len(), 2);
    }

    #[test]
    fn flatten_entries_draws_file_order_with_the_active_path_marked() {
        // A fork at the root prompt: file order is the parent line, the
        // abandoned branch, then the active one — whose leaf is last. The
        // two children are a fork, so both step right one level.
        let entries = vec![
            entry("m1", None),
            entry("m2", Some("m1")),
            entry("m3", Some("m1")),
        ];
        let rows = flatten_entries(&entries);
        let drawn: Vec<(usize, usize, bool)> = rows
            .iter()
            .map(|row| (row.depth, row.children, row.on_active))
            .collect();
        assert_eq!(
            drawn,
            vec![(0, 2, true), (1, 0, false), (1, 0, true)],
            "the forked parent marks the branch; the leaf is last"
        );
    }

    #[test]
    fn flatten_entries_keeps_a_linear_chain_flush() {
        // A real session is a linear chain — every entry's parent is the
        // one before it — and the drawing must not turn that into a
        // staircase: depth counts forks, not chain length.
        let entries = vec![
            entry("m1", None),
            entry("m2", Some("m1")),
            entry("m3", Some("m2")),
        ];
        let rows = flatten_entries(&entries);
        let depths: Vec<usize> = rows.iter().map(|row| row.depth).collect();
        assert_eq!(depths, vec![0, 0, 0], "no forks, no indent");
        assert_eq!(rows[0].children, 1);
        assert_eq!(rows[2].children, 0, "the leaf has no children");
    }

    #[test]
    fn flatten_entries_marks_everything_when_the_chain_breaks() {
        // An orphan (parent id nothing owns) is its own root, and with no
        // leaf to walk the fallback marks the whole tree active — the same
        // rule `active_branch` applies.
        let entries = vec![entry("m1", Some("ghost")), entry("m2", Some("m1"))];
        let rows = flatten_entries(&entries);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.on_active));
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].depth, 0, "one child is not a fork");
    }

    #[test]
    fn flatten_nodes_keeps_wire_order_under_each_root() {
        use pi_rpc::protocol::TreeNode;
        let node = |id: &str, parent: Option<&str>, children: Vec<TreeNode>| TreeNode {
            entry: entry(id, parent),
            children,
        };
        let tree = vec![node(
            "m1",
            None,
            vec![
                node("m2", Some("m1"), vec![]),
                node("m3", Some("m1"), vec![node("m4", Some("m3"), vec![])]),
            ],
        )];
        let rows = flatten_nodes(&tree, Some("m4"));
        let order: Vec<(&str, usize, bool)> = rows
            .iter()
            .map(|row| (row.entry.id.as_str(), row.depth, row.on_active))
            .collect();
        assert_eq!(
            order,
            vec![
                ("m1", 0, true),
                ("m2", 1, false),
                ("m3", 1, true),
                // m3 has a single child, so m4 stays at its level.
                ("m4", 1, true)
            ]
        );
    }

    #[test]
    fn compaction_tokens_reads_the_reported_range() {
        let full: serde_json::Value = serde_json::from_str(
            r#"{"summary":"s","firstKeptEntryId":"e1","tokensBefore":150000,"estimatedTokensAfter":32000}"#,
        )
        .unwrap();
        assert_eq!(compaction_tokens(&full), Some((150_000, 32_000)));

        let no_estimate: serde_json::Value =
            serde_json::from_str(r#"{"tokensBefore":150000}"#).unwrap();
        assert_eq!(compaction_tokens(&no_estimate), None);

        let aborted: serde_json::Value = serde_json::Value::Null;
        assert_eq!(compaction_tokens(&aborted), None);
    }

    #[test]
    fn tool_images_extracts_only_image_blocks() {
        use pi_rpc::protocol::{ToolResultBlock, ToolResultContent};
        let result = ToolResultContent {
            content: vec![
                ToolResultBlock::Text {
                    text: "screenshot:".into(),
                },
                ToolResultBlock::Image {
                    data: "aGVsbG8=".into(),
                    mime_type: "image/png".into(),
                },
                ToolResultBlock::Unknown,
            ],
            details: None,
        };
        let images = tool_images(&result.content);
        assert_eq!(images.len(), 1);
        let decoded = images[0].image().expect("the payload decodes");
        assert_eq!(decoded.format, gpui::ImageFormat::Png);
        assert_eq!(decoded.id, image_id(b"hello"));
    }

    #[test]
    fn every_format_the_sniffer_accepts_decodes_as_itself() {
        // A mismatch here is invisible: gpui just draws nothing.
        for mime in [
            "image/png",
            "image/jpeg",
            "image/gif",
            "image/webp",
            "image/bmp",
        ] {
            assert_eq!(image_format(mime).mime_type(), mime);
        }
    }

    #[test]
    fn images_decode_once_and_only_when_painted() {
        let stored = StoredImage::from_base64("aGVsbG8=", "image/png");
        assert!(
            stored.decoded.get().is_none(),
            "nothing is decoded at construction"
        );
        let first = stored.image().expect("hello decodes").clone();
        let again = stored.image().expect("cached").clone();
        assert!(
            Arc::ptr_eq(&first, &again),
            "the second paint reuses the arc"
        );
        assert_eq!(first.id, image_id(b"hello"));
        assert!(
            stored.source.borrow().is_none(),
            "the raw payload is released once gpui owns a copy"
        );

        // A broken payload reports failure once and remembers it.
        let broken = StoredImage::from_base64("not base64!!", "image/png");
        assert!(broken.image().is_none());
        assert!(broken.decoded.get().is_some(), "the failure is cached too");
    }

    #[test]
    fn compact_tokens_label_scales() {
        assert_eq!(compact_tokens_label(900), "900");
        assert_eq!(compact_tokens_label(15_000), "15.0k");
        assert_eq!(compact_tokens_label(1_234_567), "1.2M");
    }

    #[test]
    fn queue_choice_keys_round_trip() {
        for choice in [QueueChoice::Steer, QueueChoice::FollowUp] {
            assert_eq!(QueueChoice::from_key(choice.key()), Some(choice));
        }
        assert_eq!(QueueChoice::from_key("other"), None);
        assert_eq!(QueueChoice::default(), QueueChoice::Steer);
    }

    pub(super) fn empty_state() -> AppState {
        AppState {
            conn: Conn::Idle,
            environment: Environment::default(),
            cwd: None,
            transcript: Vec::new(),
            streaming: false,
            models: Vec::new(),
            current_model: None,
            thinking_levels: Vec::new(),
            thinking_level: None,
            session_groups: Vec::new(),
            sidebar_rows: Vec::new(),
            collapsed_projects: std::collections::HashSet::new(),
            collapsed_sessions: HashSet::new(),
            last_error: String::new(),
            conn_gen: 0,
            probe_fail: 0,
            recovering: None,
            user_projects: Vec::new(),
            project_labels: HashMap::new(),
            pinned_sessions: HashSet::new(),
            archived_sessions: HashSet::new(),
            session_name: None,
            session_file: None,
            session_id: None,
            draft_session_file: None,
            awaiting_new_session_file: false,
            last_session_loaded: false,
            stats: None,
            auto_compaction: None,
            auto_retry: None,
            retrying: false,
            notices: VecDeque::new(),
            next_notice_id: 1,
            last_project: None,
            commands: Vec::new(),
            workspace_files: Vec::new(),
            pending_dialog: None,
            pending_images: Vec::new(),
            next_image_key: 1,
            next_shell_id: 1,
            session_epoch: 0,
            session_tree: None,
            session_gen: 0,
            pending_steers: Vec::new(),
            pending_follow_ups: Vec::new(),
            queue_mode: QueueChoice::Steer,
            queued_steers: Vec::new(),
            queued_follow_ups: Vec::new(),
            expanded_turns: std::collections::HashSet::new(),
            open_view_ix: None,
            turn_running: false,
            changes: Vec::new(),
            changes_seq: 0,
            pending_writes: HashMap::new(),
            pending_composer_text: None,
            pending_voice_text: None,
            search_query: String::new(),
            steer_mode: None,
            follow_up_mode: None,
            search_gen: 0,
            content_hits: Vec::new(),
            session_scan: Arc::new(Mutex::new(sessions::SessionScanner::default())),
            client: None,
        }
    }

    /// One scanned session summary for sidebar-row tests.
    pub(super) fn summary(cwd: &str, id: &str, path: &str) -> sessions::SessionSummary {
        sessions::SessionSummary {
            path: std::path::PathBuf::from(path),
            session_id: id.to_string(),
            cwd: cwd.to_string(),
            timestamp: None,
            updated_secs: Some(100),
            name: Some(format!("session {id}")),
            preview: None,
            message_count: 1,
            parent_session: None,
        }
    }

    fn message_entry(id: &str, parent: Option<&str>, message: AgentMessage) -> SessionEntry {
        SessionEntry {
            entry_type: "message".into(),
            id: id.into(),
            parent_id: parent.map(str::to_string),
            timestamp: None,
            message: Some(message),
            summary: None,
        }
    }

    #[test]
    fn notices_queue_without_losing_distinct_messages() {
        let mut state = empty_state();
        state.push_notice(NoticeKind::Info, "compacting".into());
        state.push_notice_keyed("retrying", NoticeKind::Warn, "attempt 1/3".into());
        // A keyed retry replaces its predecessor instead of stacking.
        state.push_notice_keyed("retrying", NoticeKind::Warn, "attempt 2/3".into());
        assert_eq!(state.notices.len(), 2);
        assert_eq!(
            state
                .notices
                .iter()
                .find(|n| n.key == "retrying")
                .unwrap()
                .text,
            "attempt 2/3"
        );

        state.remove_notice_key("retrying");
        assert_eq!(state.notices.len(), 1);
        assert_eq!(state.notices[0].text, "compacting");
    }

    #[test]
    fn removing_a_user_bubble_keeps_turn_folds_aligned() {
        let mut state = empty_state();
        state.transcript = vec![
            TranscriptItem::User {
                text: "a".into(),
                time: None,
                images: Vec::new(),
            },
            TranscriptItem::Turn {
                started: Instant::now(),
                took: None,
            },
            TranscriptItem::User {
                text: "b".into(),
                time: None,
                images: Vec::new(),
            },
        ];
        state.expanded_turns.insert(1);

        state.remove_last_user_text("b");
        assert_eq!(
            state.expanded_turns,
            [1].into(),
            "removing the row after the turn does not move it"
        );

        state.remove_last_user_text("a");
        assert_eq!(
            state.expanded_turns,
            [0].into(),
            "removing a row before the turn shifts its index"
        );
    }

    #[test]
    fn finalize_stops_a_running_tool() {
        let mut state = empty_state();
        state.transcript.push(TranscriptItem::Tool(ToolView {
            call_id: "call-1".into(),
            name: "bash".into(),
            args: None,
            running: true,
            failed: false,
            result: None,
            images: Vec::new(),
            started: Instant::now(),
            took: None,
        }));

        state.finalize_open_views();
        match &state.transcript[0] {
            TranscriptItem::Tool(card) => {
                assert!(!card.running);
                assert!(card.failed);
                assert!(card.took.is_some());
            }
            other => panic!("expected tool card, got {other:?}"),
        }
    }

    #[test]
    fn user_images_restore_from_history() {
        use pi_rpc::protocol::{UserContent, UserContentBlock, UserMessage};
        let user = UserMessage {
            content: UserContent::Blocks(vec![
                UserContentBlock::Image {
                    data: "aGVsbG8=".into(),
                    mime_type: "image/png".into(),
                },
                UserContentBlock::Text {
                    text: "look".into(),
                },
            ]),
            timestamp: 1.0,
            attachments: None,
        };
        let images = user_images(&user);
        assert_eq!(images.len(), 1);
        // Restoring is cheap: the payload is only decoded when it is painted.
        let decoded = images[0].image().expect("the history image decodes");
        assert_eq!(decoded.id, image_id(b"hello"));
        assert_eq!(decoded.format, gpui::ImageFormat::Png);
    }

    #[test]
    fn user_projects_merge_by_normalized_cwd() {
        let groups = vec![SessionGroup {
            cwd: "C:\\dev\\x".into(),
            sessions: Vec::new(),
        }];
        let merged = merge_user_projects(groups, &["C:/dev/x/".into()]);
        assert_eq!(merged.len(), 1, "separator/trailing-slash variants fold");
    }

    #[test]
    fn load_entries_follows_the_branch_and_orders_cards_after_messages() {
        let mut state = empty_state();
        let user = AgentMessage::User(pi_rpc::protocol::UserMessage {
            content: pi_rpc::protocol::UserContent::Text("hi".into()),
            timestamp: 1.0,
            attachments: None,
        });
        let assistant = AgentMessage::Assistant(pi_rpc::protocol::AssistantMessage {
            content: vec![
                pi_rpc::protocol::AssistantContent::Text {
                    text: "hello".into(),
                },
                pi_rpc::protocol::AssistantContent::ToolCall(pi_rpc::protocol::ToolCall {
                    id: "call-1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": "ls"}),
                }),
            ],
            api: None,
            provider: None,
            model: None,
            usage: None,
            stop_reason: None,
            error_message: None,
            timestamp: 2.0,
        });
        let result = AgentMessage::ToolResult(pi_rpc::protocol::ToolResultMessage {
            tool_call_id: "call-1".into(),
            tool_name: "bash".into(),
            content: vec![pi_rpc::protocol::ToolResultBlock::Text {
                text: "a.txt".into(),
            }],
            details: None,
            usage: None,
            is_error: false,
            timestamp: 3.0,
        });
        let abandoned = AgentMessage::User(pi_rpc::protocol::UserMessage {
            content: pi_rpc::protocol::UserContent::Text("abandoned".into()),
            timestamp: 4.0,
            attachments: None,
        });
        let entries = vec![
            message_entry("u1", None, user),
            message_entry("a1", Some("u1"), assistant),
            message_entry("t1", Some("a1"), result),
            message_entry("x1", Some("u1"), abandoned),
        ];

        state.load_entries(&entries, Some("t1"), "context compacted", "branch summary");

        let kinds = state
            .transcript
            .iter()
            .map(|item| match item {
                TranscriptItem::User { text, .. } => format!("user:{text}"),
                TranscriptItem::Turn { .. } => "turn".to_string(),
                TranscriptItem::Assistant(view) => format!("assistant:{}", view.text()),
                TranscriptItem::Tool(card) => {
                    format!("tool:{}:{:?}", card.name, card.result.as_deref())
                }
                TranscriptItem::Shell { .. } => "shell".to_string(),
                TranscriptItem::Notice { text, .. } => format!("notice:{text}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "user:hi",
                "turn",
                "assistant:hello",
                "tool:bash:Some(\"a.txt\")"
            ],
            "only the active branch is rendered, its status line follows the prompt, and the card follows the message"
        );
    }

    #[test]
    fn cancelled_session_actions_are_recognized() {
        let response = Response {
            id: None,
            record_type: "response".into(),
            command: "switch_session".into(),
            success: true,
            error: None,
            data: Some(serde_json::json!({"cancelled": true})),
        };
        assert!(session_action_cancelled(&response));

        let response = Response {
            data: Some(serde_json::json!({"cancelled": false})),
            ..response
        };
        assert!(!session_action_cancelled(&response));
    }

    const PATCH: &str = "--- src/a.rs
+++ src/a.rs
@@ -1,3 +1,4 @@
 let a = 1;
-let b = 2;
+let b = 3;
+let c = 4;
 let d = 5;
";

    #[test]
    fn a_finished_turn_folds_its_content_until_reopened() {
        let user = || TranscriptItem::User {
            text: "hi".into(),
            time: None,
            images: Vec::new(),
        };
        let assistant = || TranscriptItem::Assistant(Box::new(AssistantView::streaming()));
        let turn = |took: Option<Duration>| TranscriptItem::Turn {
            started: Instant::now(),
            took,
        };
        let items = vec![
            user(),
            turn(Some(Duration::from_secs(4))),
            assistant(),
            TranscriptItem::Tool(ToolView {
                call_id: "c".into(),
                name: "bash".into(),
                args: None,
                running: false,
                failed: false,
                result: None,
                images: Vec::new(),
                started: Instant::now(),
                took: None,
            }),
            user(),
            turn(None),
            assistant(),
        ];
        let none = std::collections::HashSet::new();
        assert!(!turn_folded_for(&items, 1, &none), "the status row itself");
        assert!(
            turn_folded_for(&items, 2, &none),
            "text stays visible though"
        );
        assert!(turn_folded_for(&items, 3, &none), "tool hides while folded");
        assert!(
            !turn_folded_for(&items, 6, &none),
            "running turn stays open"
        );

        let mut open = std::collections::HashSet::new();
        open.insert(1u64);
        assert!(!turn_folded_for(&items, 3, &open), "re-opened shows tools");
    }

    #[test]
    fn restored_turns_get_a_status_line_with_the_timestamped_duration() {
        let mut state = empty_state();
        let user_at = |secs: f64| {
            AgentMessage::User(pi_rpc::protocol::UserMessage {
                content: pi_rpc::protocol::UserContent::Text("again".into()),
                timestamp: secs,
                attachments: None,
            })
        };
        let assistant_at = |secs: f64| {
            AgentMessage::Assistant(pi_rpc::protocol::AssistantMessage {
                content: Vec::new(),
                api: None,
                provider: None,
                model: None,
                usage: None,
                stop_reason: None,
                error_message: None,
                timestamp: secs,
            })
        };
        let entries = vec![
            message_entry("u1", None, user_at(100.0)),
            message_entry("a1", Some("u1"), assistant_at(130.0)),
            message_entry("u2", Some("a1"), user_at(200.0)),
            message_entry("a2", Some("u2"), assistant_at(230.0)),
        ];
        state.load_entries(&entries, Some("a2"), "context compacted", "branch summary");

        let kinds: Vec<String> = state
            .transcript
            .iter()
            .map(|item| match item {
                TranscriptItem::Turn { took, .. } => format!(
                    "turn({})",
                    took.map(|took| took.as_secs().to_string())
                        .unwrap_or_else(|| "running".into())
                ),
                TranscriptItem::User { .. } => "user".into(),
                TranscriptItem::Assistant(_) => "assistant".into(),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "user",
                "turn(30)",
                "assistant",
                "user",
                "turn(30)",
                "assistant"
            ],
            "each restored turn carries its finished status line, under its prompt"
        );
        // A finished status line folds its turn until re-opened.
        let none = std::collections::HashSet::new();
        assert!(turn_folded_for(&state.transcript, 2, &none));
        assert!(
            !turn_folded_for(&state.transcript, 0, &none),
            "the prompt itself never folds"
        );
    }

    #[test]
    fn fuzzy_matches_admits_subsequences_but_not_gaps() {
        // Substring still works.
        assert!(fuzzy_matches("新会话", "会话"));
        // Subsequence: every character in order.
        assert!(fuzzy_matches("新会话", "新话"));
        assert!(fuzzy_matches("DeepSeek V4 Pro", "dvp"));
        // Order matters: no match when a character is missing or reversed.
        assert!(!fuzzy_matches("新会话", "话新"));
        assert!(!fuzzy_matches("DeepSeek V4 Pro", "zz"));
    }

    #[test]
    fn palette_items_filter_cap_and_order() {
        let mut state = empty_state();
        state.commands = vec![pi_rpc::protocol::CommandInfo {
            name: "review-pr".into(),
            description: None,
            source: None,
            source_info: None,
        }];
        state.models = vec![pi_rpc::protocol::Model {
            id: "gpt".into(),
            name: "GPT-5".into(),
            api: None,
            provider: Some("openai".into()),
            base_url: None,
            reasoning: false,
            input: Vec::new(),
            context_window: None,
            max_tokens: None,
            cost: None,
        }];
        state.thinking_levels = vec![ThinkingLevel::High];
        state.session_groups = vec![SessionGroup {
            cwd: "D:/a".into(),
            sessions: vec![super::tests::summary("D:/a", "s1", "D:/a/s1.jsonl")],
        }];
        let actions = vec![("New chat".to_string(), PaletteAction::NewChat)];

        // Order: file, command, model, thinking, session, action.
        let items = state.palette_items("", &[], &actions);
        let kinds: Vec<PaletteKind> = items.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            [
                PaletteKind::Command,
                PaletteKind::Model,
                PaletteKind::Thinking,
                PaletteKind::Session,
                PaletteKind::Action,
            ]
        );
        // Workspace files lead the list when provided.
        state.workspace_files = vec!["src/main.rs".to_string()];
        let kinds: Vec<PaletteKind> = state
            .palette_items("", &state.workspace_files, &actions)
            .iter()
            .map(|item| item.kind)
            .collect();
        assert_eq!(kinds[0], PaletteKind::File);

        // The query filters across every kind.
        let kinds: Vec<PaletteKind> = state
            .palette_items("gpt", &[], &actions)
            .iter()
            .map(|item| item.kind)
            .collect();
        assert_eq!(kinds, [PaletteKind::Model]);
        let kinds: Vec<PaletteKind> = state
            .palette_items("session s1", &[], &actions)
            .iter()
            .map(|item| item.kind)
            .collect();
        assert_eq!(kinds, [PaletteKind::Session]);
        assert!(state.palette_items("zzz", &[], &actions).is_empty());
    }

    #[test]
    fn match_ranges_folds_case_without_shifting_byte_offsets() {
        // Case folding on ASCII ("PIN" inside "PINNING").
        assert_eq!(match_ranges("Rust async PINNING", "pin"), vec![11..14]);
        // Multibyte text before the match must not shift the offsets.
        let text = "把 pin 固定住";
        let ranges = match_ranges(text, "pin");
        assert_eq!(ranges.len(), 1);
        assert_eq!(&text[ranges[0].clone()], "pin");
        // Multiple hits, including an adjacent pair.
        assert_eq!(match_ranges("ab abab", "ab").len(), 3);
        // A needle longer than the haystack, and an empty needle, match nothing.
        assert!(match_ranges("pin", "pinned").is_empty());
        assert!(match_ranges("pin", "").is_empty());
    }

    #[test]
    fn highlighted_blocks_mark_matching_inline_runs() {
        let blocks = parse_markdown("Say **PIN** twice: pin.\n\n```rust\npin\n```");
        let marked = highlighted_blocks(&blocks, "pin");
        // The paragraph's inline carries a Mark run for each occurrence; the
        // code fence keeps its text unstyled (it draws through the code hook).
        let mut marks = Vec::new();
        for node in marked.iter() {
            if let ely_gpui_component::documents::MarkdownBlock::Paragraph(inline) = node {
                for (range, style) in &inline.styles {
                    if *style == ely_gpui_component::documents::Style::Mark {
                        marks.push(inline.text[range.clone()].to_lowercase());
                    }
                }
            }
        }
        assert_eq!(marks, vec!["pin".to_string(), "pin".to_string()]);
        // An empty query returns the blocks untouched.
        let untouched = highlighted_blocks(&blocks, "");
        assert_eq!(untouched.len(), blocks.len());
    }

    #[test]
    fn find_matches_scans_visible_text_case_insensitively() {
        let user = |text: &'static str| TranscriptItem::User {
            text: text.into(),
            time: None,
            images: Vec::new(),
        };
        let assistant = |text: &'static str| {
            TranscriptItem::Assistant(Box::new(AssistantView::from_message(
                &pi_rpc::protocol::AssistantMessage {
                    content: vec![pi_rpc::protocol::AssistantContent::Text { text: text.into() }],
                    api: None,
                    provider: None,
                    model: None,
                    usage: None,
                    stop_reason: None,
                    error_message: None,
                    timestamp: 1.0,
                },
            )))
        };
        let items = vec![
            user("Rust async pinning"),
            TranscriptItem::Turn {
                started: Instant::now(),
                took: None,
            },
            assistant("the pin stays"),
            TranscriptItem::Tool(ToolView {
                call_id: "c".into(),
                name: "bash".into(),
                args: None,
                running: false,
                failed: false,
                result: Some("ls -la".into()),
                images: Vec::new(),
                started: Instant::now(),
                took: None,
            }),
            TranscriptItem::Notice {
                kind: NoticeKind::Info,
                text: "reconnected".into(),
            },
        ];
        assert_eq!(find_matches(&items, "RUST"), vec![0], "user text");
        assert_eq!(find_matches(&items, "PIN"), vec![0, 2], "case folds");
        assert_eq!(find_matches(&items, "ls -la"), vec![3], "tool results");
        assert_eq!(find_matches(&items, "connect"), vec![4], "notices");
        assert!(find_matches(&items, "  ").is_empty(), "blank query");
        assert!(find_matches(&items, "zzz").is_empty());
    }

    #[test]
    fn the_fork_point_is_the_user_prompt_that_started_the_turn() {
        let user = |text: &str| TranscriptItem::User {
            text: text.into(),
            time: None,
            images: Vec::new(),
        };
        let assistant = || TranscriptItem::Assistant(Box::new(AssistantView::streaming()));
        let items = vec![user("hi"), assistant(), user("hi"), assistant()];
        assert_eq!(fork_point_for(&items, 1), Some(("hi".to_string(), 0)));
        assert_eq!(fork_point_for(&items, 3), Some(("hi".to_string(), 1)));
        // Hovering a user prompt forks from itself, occurrence counted.
        assert_eq!(fork_point_for(&items, 0), Some(("hi".to_string(), 0)));
        assert_eq!(fork_point_for(&items, 2), Some(("hi".to_string(), 1)));
        assert_eq!(
            fork_point_for(&items, 1),
            Some(("hi".to_string(), 0)),
            "assistant rows still fork from their starting prompt"
        );
    }

    #[test]
    fn timestamps_understand_seconds_and_milliseconds() {
        assert_eq!(unix_secs(0.0), None);
        assert_eq!(unix_secs(1_762_700_000.0), Some(1_762_700_000));
        assert_eq!(unix_secs(1_762_700_000_000.0), Some(1_762_700_000));
    }

    #[test]
    fn a_patch_becomes_hunks_with_both_sides_numbered() {
        let (path, hunks) = parse_patch(PATCH).expect("a patch with hunks parses");
        assert_eq!(path, "src/a.rs");
        assert_eq!(hunks.len(), 1);
        match &hunks[0] {
            Stretch::Hunk { header, lines } => {
                assert_eq!(header.as_ref(), "@@ -1,3 +1,4 @@");
                let kinds: Vec<LineKind> = lines.iter().map(|line| line.kind).collect();
                assert_eq!(
                    kinds,
                    [
                        LineKind::Same,
                        LineKind::Removed,
                        LineKind::Added,
                        LineKind::Added,
                        LineKind::Same
                    ]
                );
                assert_eq!(lines[0].old, Some(1));
                assert_eq!(lines[0].new, Some(1));
                assert_eq!(lines[2].new, Some(2), "the first added line lands at 2");
                assert_eq!(lines[4].old, Some(3));
                assert_eq!(lines[4].new, Some(4));
            }
            other => panic!("expected a hunk, got {other:?}"),
        }
        assert_eq!(stretches_stat(&hunks), (2, 1));
    }

    #[test]
    fn git_style_prefixes_are_stripped_from_the_path() {
        let patch = "--- a/src/x.rs
+++ b/src/x.rs
@@ -1 +1 @@
-a
+b
";
        let (path, _) = parse_patch(patch).expect("parses");
        assert_eq!(path, "src/x.rs");
    }

    #[test]
    fn a_patch_without_hunks_is_not_a_change() {
        assert!(
            parse_patch(
                "--- a
+++ b
"
            )
            .is_none()
        );
    }

    #[test]
    fn a_write_shows_its_whole_file_as_added() {
        let hunks = added_stretches(
            "one
two
",
        );
        assert_eq!(stretches_stat(&hunks), (2, 0));
        match &hunks[0] {
            Stretch::Hunk { header, lines } => {
                assert_eq!(header.as_ref(), "@@ -0,0 +1,2 @@");
                assert_eq!(lines[1].text.as_ref(), "two");
                assert_eq!(lines[1].new, Some(2));
            }
            other => panic!("expected a hunk, got {other:?}"),
        }
    }

    #[test]
    fn edits_to_one_file_merge_into_one_row() {
        let mut state = empty_state();
        state.record_patch(PATCH);
        state.record_patch(PATCH);
        assert_eq!(state.changes.len(), 1, "one file, one row");
        let change = &state.changes[0];
        assert_eq!(change.path.as_ref(), "src/a.rs");
        assert_eq!((change.added, change.removed), (4, 2));
        assert_eq!(change.stretches.len(), 2, "both edits stay viewable");
    }

    #[test]
    fn a_restored_session_rebuilds_its_changes() {
        let mut state = empty_state();
        let call = pi_rpc::protocol::ToolCall {
            id: "call-w".into(),
            name: "write".into(),
            arguments: serde_json::json!({"path": "notes.md", "content": "hello
"}),
        };
        let assistant = AgentMessage::Assistant(pi_rpc::protocol::AssistantMessage {
            content: vec![
                pi_rpc::protocol::AssistantContent::Text {
                    text: "writing".into(),
                },
                pi_rpc::protocol::AssistantContent::ToolCall(call),
            ],
            api: None,
            provider: None,
            model: None,
            usage: None,
            stop_reason: None,
            error_message: None,
            timestamp: 1.0,
        });
        let result = AgentMessage::ToolResult(pi_rpc::protocol::ToolResultMessage {
            tool_call_id: "call-w".into(),
            tool_name: "write".into(),
            content: Vec::new(),
            details: None,
            usage: None,
            is_error: false,
            timestamp: 2.0,
        });
        let edit = AgentMessage::ToolResult(pi_rpc::protocol::ToolResultMessage {
            tool_call_id: "call-e".into(),
            tool_name: "edit".into(),
            content: Vec::new(),
            details: Some(serde_json::json!({ "patch": PATCH })),
            usage: None,
            is_error: false,
            timestamp: 3.0,
        });
        let entries = vec![
            message_entry("a1", None, assistant),
            message_entry("t1", Some("a1"), result),
            message_entry("t2", Some("t1"), edit),
        ];
        state.load_entries(&entries, Some("t2"), "context compacted", "branch summary");

        let paths: Vec<&str> = state
            .changes
            .iter()
            .map(|change| change.path.as_ref())
            .collect();
        assert_eq!(paths, ["src/a.rs", "notes.md"], "newest edit first");
        assert_eq!(state.changes[1].added, 1);
    }
}

/// The largest image one message may carry, per attachment.
pub const MAX_IMAGE_BYTES: usize = 50 * 1024 * 1024;

/// Where staged images' thumbnails live.
fn preview_dir() -> PathBuf {
    std::env::temp_dir().join("pido-previews")
}

/// An image staged for the next message: raw bytes plus the mime pi needs.
#[derive(Debug, Clone)]
pub struct PendingImage {
    pub key: String,
    pub name: String,
    pub mime: String,
    /// The staged bytes. Shared by arc with the transcript row's thumbnail, so
    /// sending an image copies it once (into gpui's `Image`) instead of twice.
    pub data: Arc<Vec<u8>>,
    /// The staged bytes written to a temp file, for the chip's thumbnail.
    pub preview: PathBuf,
}

enum ImageStageError {
    Unsupported,
    TooLarge { size: usize, max: usize },
}

/// Sniff an image's format from its magic bytes: `(mime, extension)`.
fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    const MIME_PNG: &str = "image/png";
    const MIME_JPEG: &str = "image/jpeg";
    const MIME_GIF: &str = "image/gif";
    const MIME_WEBP: &str = "image/webp";
    const MIME_BMP: &str = "image/bmp";
    let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let jpeg = [0xffu8, 0xd8, 0xff];
    let riff = b"RIFF";
    let webp = b"WEBP";
    if bytes.starts_with(&png) {
        Some((MIME_PNG, "png"))
    } else if bytes.starts_with(&jpeg) {
        Some((MIME_JPEG, "jpg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some((MIME_GIF, "gif"))
    } else if bytes.len() >= 12 && bytes.starts_with(riff) && bytes[8..12] == *webp {
        Some((MIME_WEBP, "webp"))
    } else if bytes.starts_with(b"BM") {
        Some((MIME_BMP, "bmp"))
    } else {
        None
    }
}

/// Read the image files at `paths` into staged attachments; non-image files
/// are skipped with a notice.
pub fn stage_image_files(state: &Entity<AppState>, paths: &[std::path::PathBuf], cx: &mut App) {
    let state = state.clone();
    let paths = paths.to_vec();
    cx.spawn(async move |cx| {
        for path in paths {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let read_path = path.clone();
            let bytes = cx
                .background_executor()
                .spawn(async move { std::fs::read(&read_path) })
                .await;
            let Ok(bytes) = bytes else {
                continue;
            };
            state.update(cx, |s, cx| {
                if s.stage_image(Some(name), bytes, cx) {
                    cx.notify();
                }
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod image_tests {
    use super::MAX_IMAGE_BYTES;
    use super::tests::empty_state;

    #[test]
    fn stage_sniffs_formats_and_rejects_junk() {
        let mut state = empty_state();
        let png = [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        assert!(state.stage_image_impl(None, png.to_vec()).is_ok());
        assert_eq!(state.pending_images.len(), 1);
        assert_eq!(state.pending_images[0].mime, "image/png");
        assert_eq!(state.pending_images[0].name, "img-1.png");
        // A thumbnail file is staged beside the bytes for the chip.
        assert!(state.pending_images[0].preview.is_file());

        assert!(
            state
                .stage_image_impl(Some("photo.jpg".into()), vec![0xff, 0xd8, 0xff, 0xaa])
                .is_ok()
        );
        assert_eq!(state.pending_images[1].mime, "image/jpeg");

        assert!(state.stage_image_impl(None, b"just text".to_vec()).is_err());
        assert_eq!(state.pending_images.len(), 2, "junk must not stage");

        let removed_preview = state.pending_images[0].preview.clone();
        state.remove_image("img-1");
        assert_eq!(state.pending_images.len(), 1);
        assert_eq!(state.pending_images[0].name, "photo.jpg");
        assert!(!removed_preview.is_file(), "preview file cleaned up");
    }

    #[test]
    fn oversized_images_are_refused() {
        let mut state = empty_state();
        let big = vec![0x89u8, b'P', b'N', b'G', 0, 0, 0, 0]
            .into_iter()
            .chain(std::iter::repeat_n(0u8, MAX_IMAGE_BYTES + 1))
            .collect::<Vec<_>>();
        assert!(state.stage_image_impl(None, big).is_err());
        assert!(state.pending_images.is_empty());
    }
}

#[cfg(test)]
mod sidebar_tests {
    use super::*;

    fn group(cwd: &str, sessions: usize) -> SessionGroup {
        SessionGroup {
            cwd: cwd.to_string(),
            sessions: (0..sessions)
                .map(|ix| pi_rpc::sessions::SessionSummary {
                    path: std::path::PathBuf::from(format!("{cwd}/s{ix}.jsonl")),
                    session_id: format!("s{ix}"),
                    cwd: cwd.to_string(),
                    timestamp: None,
                    updated_secs: Some(100),
                    name: Some(format!("session {ix}")),
                    preview: None,
                    message_count: 1,
                    parent_session: None,
                })
                .collect(),
        }
    }

    #[test]
    fn folding_a_project_hides_its_sessions() {
        let groups = vec![group("D:/a", 3), group("D:/b", 2)];
        let open = flatten_groups(
            &groups,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(open.len(), 2 + 3 + 2, "two headers and five sessions");

        let mut folded = std::collections::HashSet::new();
        folded.insert("D:/a".to_string());
        let rows = flatten_groups(
            &groups,
            &folded,
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            rows.len(),
            2 + 2,
            "the folded project keeps only its header"
        );
        match &rows[0] {
            SidebarRow::Group {
                folded: is_folded,
                sessions,
                ..
            } => {
                assert!(is_folded);
                assert_eq!(*sessions, 3);
            }
            other => panic!("expected a group row, got {other:?}"),
        }
        match &rows[1] {
            SidebarRow::Group {
                folded: is_folded, ..
            } => assert!(!is_folded),
            other => panic!("expected the second group, got {other:?}"),
        }
    }

    #[test]
    fn pinned_sessions_lead_and_archived_ones_fold_to_the_bottom() {
        let groups = vec![group("D:/a", 3), group("D:/b", 1)];
        let mut pinned = HashSet::new();
        pinned.insert(session_key("D:/a/s2.jsonl"));

        let rows = flatten_groups(
            &groups,
            &Default::default(),
            &Default::default(),
            &pinned,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        match &rows[1] {
            SidebarRow::Session { path, pinned, .. } => {
                assert!(path.ends_with("s2.jsonl"), "the pinned session leads");
                assert!(pinned);
            }
            other => panic!("expected a session row, got {other:?}"),
        }
        assert_eq!(rows.len(), 2 + 4, "both projects unfolded");

        let mut archived = HashSet::new();
        archived.insert(session_key("D:/a/s1.jsonl"));
        let rows = flatten_groups(
            &groups,
            &Default::default(),
            &Default::default(),
            &HashSet::new(),
            &archived,
            &Default::default(),
            &Default::default(),
        );
        let group_a = match &rows[0] {
            SidebarRow::Group { sessions, .. } => *sessions,
            other => panic!("expected a group, got {other:?}"),
        };
        assert_eq!(group_a, 2, "the archived session leaves its project");
        match rows.last().unwrap() {
            SidebarRow::Session { path, archived, .. } => {
                assert!(path.ends_with("s1.jsonl"));
                assert!(archived);
            }
            other => panic!("expected the archived session last, got {other:?}"),
        }
        match &rows[rows.len() - 2] {
            SidebarRow::Group {
                archived: is_archive,
                ..
            } => assert!(is_archive, "the archive fold precedes its rows"),
            other => panic!("expected the archive fold, got {other:?}"),
        }
    }

    #[test]
    fn toggling_folds_and_unfolds() {
        let mut collapsed = std::collections::HashSet::new();
        toggle_fold(&mut collapsed, "D:/a");
        assert!(collapsed.contains("D:/a"));
        toggle_fold(&mut collapsed, "D:/a");
        assert!(!collapsed.contains("D:/a"));
    }

    /// A forked session: `parent` is the file path its header names.
    fn forked(cwd: &str, id: &str, path: &str, parent: Option<&str>) -> sessions::SessionSummary {
        sessions::SessionSummary {
            parent_session: parent.map(str::to_string),
            ..super::tests::summary(cwd, id, path)
        }
    }

    fn paths(rows: &[SidebarRow]) -> Vec<String> {
        rows.iter()
            .filter_map(|row| match row {
                SidebarRow::Session { path, depth, .. } => Some((path.to_string(), *depth)),
                _ => None,
            })
            .collect::<Vec<(String, usize)>>()
            .into_iter()
            .map(|(path, depth)| format!("{path}@{depth}"))
            .collect()
    }

    #[test]
    fn forks_nest_under_the_session_they_forked_from() {
        let group = SessionGroup {
            cwd: "D:/a".into(),
            sessions: vec![
                forked("D:/a", "b", "D:/a/b.jsonl", Some("D:/a/a.jsonl")),
                super::tests::summary("D:/a", "a", "D:/a/a.jsonl"),
                // A fork of the fork: two generations deep.
                forked("D:/a", "c", "D:/a/c.jsonl", Some("D:/a/b.jsonl")),
                super::tests::summary("D:/a", "other", "D:/a/other.jsonl"),
            ],
        };
        let rows = flatten_groups(
            &[group],
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            paths(&rows),
            [
                "D:/a/a.jsonl@0",
                "D:/a/b.jsonl@1",
                "D:/a/c.jsonl@2",
                "D:/a/other.jsonl@0",
            ],
            "the fork chain nests in order, unrelated sessions stay roots"
        );
    }

    #[test]
    fn pinned_forks_hoist_and_orphans_become_roots() {
        let group = SessionGroup {
            cwd: "D:/a".into(),
            sessions: vec![
                forked("D:/a", "b", "D:/a/b.jsonl", Some("D:/a/a.jsonl")),
                super::tests::summary("D:/a", "a", "D:/a/a.jsonl"),
                // Parent file is gone: an orphan lists as a root.
                forked("D:/a", "orphan", "D:/a/o.jsonl", Some("D:/a/gone.jsonl")),
            ],
        };
        let mut pinned = HashSet::new();
        pinned.insert(session_key("D:/a/b.jsonl"));
        let rows = flatten_groups(
            &[group],
            &Default::default(),
            &Default::default(),
            &pinned,
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(
            paths(&rows),
            ["D:/a/b.jsonl@0", "D:/a/a.jsonl@0", "D:/a/o.jsonl@0",],
            "the pinned fork leads as a root; the orphan stands alone"
        );
    }

    #[test]
    fn a_cycle_still_lists_every_session() {
        // Copied files could point at each other; nothing may drop.
        let group = SessionGroup {
            cwd: "D:/a".into(),
            sessions: vec![
                forked("D:/a", "x", "D:/a/x.jsonl", Some("D:/a/y.jsonl")),
                forked("D:/a", "y", "D:/a/y.jsonl", Some("D:/a/x.jsonl")),
            ],
        };
        let rows = flatten_groups(
            &[group],
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        );
        assert_eq!(rows.len(), 1 + 2, "the header plus both cycle members");
    }

    #[test]
    fn folding_a_session_hides_its_fork_subtree() {
        let group = SessionGroup {
            cwd: "D:/a".into(),
            sessions: vec![
                forked("D:/a", "b", "D:/a/b.jsonl", Some("D:/a/a.jsonl")),
                super::tests::summary("D:/a", "a", "D:/a/a.jsonl"),
                forked("D:/a", "c", "D:/a/c.jsonl", Some("D:/a/b.jsonl")),
            ],
        };
        let mut folded = HashSet::new();
        folded.insert(session_key("D:/a/a.jsonl"));
        let rows = flatten_groups(
            &[group],
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
            &folded,
            &Default::default(),
        );
        assert_eq!(
            paths(&rows),
            ["D:/a/a.jsonl@0"],
            "the folded session's forks hide with it"
        );
    }

    #[test]
    fn an_unsaved_new_session_leads_its_project() {
        let mut state = super::tests::empty_state();
        state.session_groups = vec![group("D:/a", 2), group("D:/b", 1)];
        state.cwd = Some(std::path::PathBuf::from("D:/b"));
        state.session_file = Some("D:/b/new.jsonl".into());
        state.draft_session_file = Some("D:/b/new.jsonl".into());
        state.session_id = Some("fresh".into());

        let rows = state.sidebar_rows_now();
        match &rows[0] {
            SidebarRow::Group { cwd, sessions, .. } => {
                assert_eq!(cwd.as_ref(), "D:/b", "the draft's project leads the list");
                assert_eq!(*sessions, 2, "the draft counts as one of its sessions");
            }
            other => panic!("expected the draft's project first, got {other:?}"),
        }
        match &rows[1] {
            SidebarRow::Session { path, .. } => {
                assert!(path.ends_with("new.jsonl"), "the draft row sits under it");
                assert!(state.is_draft_session(path));
            }
            other => panic!("expected the draft row, got {other:?}"),
        }
    }

    #[test]
    fn a_draft_opens_a_project_with_no_sessions_on_disk() {
        let mut state = super::tests::empty_state();
        state.session_groups = vec![group("D:/a", 1)];
        state.cwd = Some(std::path::PathBuf::from("D:/fresh"));
        state.session_file = Some("D:/fresh/new.jsonl".into());
        state.draft_session_file = Some("D:/fresh/new.jsonl".into());

        let rows = state.sidebar_rows_now();
        assert_eq!(
            rows.len(),
            4,
            "a fresh header and row, then the old project"
        );
        match &rows[0] {
            SidebarRow::Group { cwd, sessions, .. } => {
                assert_eq!(cwd.as_ref(), "D:/fresh");
                assert_eq!(*sessions, 1);
            }
            other => panic!("expected the draft's project first, got {other:?}"),
        }
    }

    #[test]
    fn a_scanned_session_replaces_its_draft_row() {
        let mut state = super::tests::empty_state();
        state.session_groups = vec![group("D:/a", 1)];
        state.cwd = Some(std::path::PathBuf::from("D:/a"));
        state.session_file = Some("D:/a/new.jsonl".into());
        state.draft_session_file = Some("D:/a/new.jsonl".into());

        assert_eq!(state.sidebar_rows_now().len(), 3);

        // The first reply writes the file; the scan now lists it under the
        // same path, so the draft must not double the row.
        state.session_groups[0]
            .sessions
            .insert(0, super::tests::summary("D:/a", "new", "D:/a/new.jsonl"));
        let rows = state.sidebar_rows_now();
        assert_eq!(rows.len(), 3, "the scanned row takes the draft's place");
        match &rows[1] {
            SidebarRow::Session { path, .. } => assert!(path.ends_with("new.jsonl")),
            other => panic!("expected the scanned session, got {other:?}"),
        }
    }

    #[test]
    fn renaming_retitles_only_the_matching_row() {
        let mut rows = vec![
            SidebarRow::Group {
                label: "a".into(),
                cwd: "D:/a".into(),
                folded: false,
                sessions: 2,
                archived: false,
            },
            SidebarRow::Session {
                path: "D:/a/one.jsonl".into(),
                session_id: "one".into(),
                title: "old".into(),
                updated: Some(1),
                pinned: false,
                archived: false,
                depth: 0,
                children: 0,
                hint: None,
            },
            SidebarRow::Session {
                path: "D:/a/two.jsonl".into(),
                session_id: "two".into(),
                title: "keep".into(),
                updated: Some(2),
                pinned: false,
                archived: false,
                depth: 0,
                children: 0,
                hint: None,
            },
        ];
        patch_session_title(&mut rows, "D:/a/one.jsonl", "renamed");
        match (&rows[1], &rows[2]) {
            (
                SidebarRow::Session { title: renamed, .. },
                SidebarRow::Session { title: kept, .. },
            ) => {
                assert_eq!(renamed.as_ref(), "renamed");
                assert_eq!(kept.as_ref(), "keep");
            }
            _ => panic!("expected two session rows"),
        }
    }
}
