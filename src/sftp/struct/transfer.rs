use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Commands sent to the SFTP worker task from the UI thread.
#[derive(Debug)]
pub enum SftpCommand {
    /// List the contents of a remote directory.
    ListDir(String),
    /// List only the folder names of a directory for path completion. Unlike
    /// `ListDir` this does not navigate the panel, change its status or touch
    /// the directory tree.
    PeekDir(String),
    /// List a directory for the command bar's path picker (#251): folders and
    /// files, in display order, without touching the SFTP panel or its tree.
    PeekEntries(String),
    /// Fill owner/group names after the initial listing is already visible.
    EnrichEntries { path: String, entries: Vec<crate::ssh::RemoteEntry> },
    /// Refresh button: re-list the directory *and* re-sync the whole expanded
    /// left tree, so external/own changes (deleted/created dirs) show up without
    /// a reconnect (#189). Plain navigation uses `ListDir` to avoid the extra
    /// per-click tree round-trips.
    RefreshDir(String),
    /// Toggle a directory node in the tree (expand if collapsed, collapse if expanded).
    ToggleTreeNode(String),
    /// Download a remote file to a local directory.
    Download {
        remote: String,
        local_dir: String,
        conflict: DownloadConflict,
        /// Applied by the worker if the target appears after the caller's
        /// existence check (the race the check alone cannot close).
        policy: DedupPolicy,
        /// Resume an interrupted download from a verified partial file.
        resume: bool,
    },
    /// Download entries straight into one local directory (the dual-pane view):
    /// files are written one after another under their own names — no remote
    /// tar, no archive — and folders are mirrored recursively.
    DownloadInto {
        remotes: Vec<String>,
        local_dir: String,
        conflict: DownloadConflict,
        resume: bool,
    },
    /// Multi-select download (#100): tar the named entries under `remote_dir`
    /// into one archive on the remote, download it, then delete the temp.
    DownloadArchive {
        remote_dir: String,
        names: Vec<String>,
        local_dir: String,
    },
    /// Cancel an in-progress transfer by its id (#100). The partial local file
    /// (and any remote temp archive) are cleaned up.
    CancelTransfer(String),
    /// Upload a local file into a remote directory. `decision` says what to do
    /// when the name is already taken (`Overwrite` truncates, `KeepBoth`
    /// renames).
    Upload {
        local: PathBuf,
        remote_dir: String,
        cleanup_after: Option<PathBuf>,
        /// What the caller decided about an already-existing remote target.
        decision: UploadDecision,
    },
    /// Re-upload an externally edited temp file to its exact original path.
    /// The local name may include a host prefix, so deriving the remote name
    /// from it would overwrite the wrong file (#318).
    UploadEdited { local: PathBuf, remote: String },
    /// Copy remote entries from this session into another SFTP session.
    CopyTo {
        remotes: Vec<String>,
        target: UnboundedSender<SftpCommand>,
        target_dir: String,
    },
    /// Copy remote entries into another folder of the *same* session (#611):
    /// a paste of remote paths that were copied in this session. Going through
    /// the same staging + upload path as `CopyTo` means folders work too, and
    /// `KeepBoth` makes a paste next to the original a duplicate (`a (1).txt`)
    /// instead of an overwrite.
    CopyWithin {
        remotes: Vec<String>,
        target_dir: String,
    },
    /// Move remote entries into a folder of the same session (#611): a row
    /// dragged onto a folder. `rename` is the move primitive; a destination
    /// that already exists is refused rather than overwritten, because SFTP
    /// servers disagree on whether `rename` may clobber.
    MoveInto {
        paths: Vec<String>,
        dir: String,
    },
    /// Delete a remote file (falls back to removing an empty directory).
    Delete(String),
    /// Download a file to a temp dir and open it with the OS default app
    /// ("Open/Edit externally", #81). When `edit` is set, watch the temp copy
    /// and re-upload on every change. `with` = which program opens it (#553).
    OpenTemp {
        remote: String,
        edit: bool,
        with: OpenWith,
    },
    /// Rename / move a remote file or directory (#69).
    Rename { from: String, to: String },
    /// Change a remote path's permission bits (POSIX mode, e.g. 0o755) (#69).
    Chmod { path: String, mode: u32 },
    /// Create an empty remote directory (#69).
    MkDir(String),
    /// Create an empty remote file (#69).
    TouchFile(String),
    /// Read a remote file's text for the built-in viewer/editor (#70).
    ReadText { remote: String, edit: bool },
    /// Double-click on a file (#493): open it in the built-in editor when it
    /// is text the editor accepts, otherwise ask the UI to download it.
    OpenOrDownload { remote: String },
    /// Overwrite a remote file with text from the built-in editor (#70).
    WriteText { remote: String, content: String },
    /// Drag-out to the OS file manager (#504): stat `roots` and walk any
    /// folders, replying with every file/folder to create on the local side.
    WalkForExport {
        roots: Vec<String>,
        reply: std::sync::mpsc::Sender<Result<Vec<ExportEntry>, String>>,
    },
    /// Drag-out (#504): stream one remote file's bytes, in order, into the
    /// bounded `chunks` channel. The stream ends when the sender is dropped;
    /// an `Err` chunk reports a failure. Dropping the receiver cancels it.
    StreamFile {
        remote: String,
        chunks: tokio::sync::mpsc::Sender<Result<Vec<u8>, String>>,
        /// The drag this file belongs to: one Transfers-panel row per drag.
        progress: Arc<DragTransfer>,
    },
    /// Drag-out finished (Explorer released the data): report the drag's
    /// final state in the Transfers panel.
    FinishDragTransfer(Arc<DragTransfer>),
    /// Pasted clipboard content (#605): write `bytes` as `name` into the
    /// owner-only paste folder under the remote home and reply with its
    /// absolute path, so the terminal can paste that path (Claude Code,
    /// Codex and similar agents attach an image given its path).
    PutPaste {
        name: String,
        bytes: Vec<u8>,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
    /// Gracefully shut down the SFTP worker.
    Close,
}

/// One item to materialise when remote files are dragged out (#504).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportEntry {
    /// Absolute remote path.
    pub remote: String,
    /// Path relative to the drop target, `/`-separated, starting with the
    /// dragged item's own name (`logs/2026/app.log`).
    pub relative: String,
    pub is_dir: bool,
    pub size: u64,
    /// Unix seconds; 0 when unknown.
    pub mtime: u64,
}

/// Progress of one drag-out (#504), shown as a single row in the Transfers
/// panel however many files Explorer pulls. Shared between the UI-side data
/// object (which creates and finishes it) and the worker's stream tasks
/// (which add bytes and emit progress).
#[derive(Debug)]
pub struct DragTransfer {
    pub id: String,
    pub name: String,
    /// Sum of all file sizes in the drag.
    pub total: u64,
    /// Bytes delivered so far, across all files.
    pub done: std::sync::atomic::AtomicU64,
    /// Flipped by the panel's Cancel button (registered as a transfer id).
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
    /// A file stopped before its end (Explorer cancelled / skipped it).
    pub interrupted: std::sync::atomic::AtomicBool,
    pub(crate) report: Mutex<DragReport>,
}

/// Emission bookkeeping for [`DragTransfer`].
#[derive(Debug, Default)]
pub(crate) struct DragReport {
    /// A row exists in the panel (some bytes were requested).
    pub started: bool,
    /// The final state was emitted; later progress is ignored.
    pub finished: bool,
    pub error: Option<String>,
    pub last_emit: Option<std::time::Instant>,
}

impl DragTransfer {
    pub fn new(id: String, name: String, total: u64) -> Self {
        Self {
            id,
            name,
            total,
            done: Default::default(),
            cancel: Default::default(),
            interrupted: Default::default(),
            report: Default::default(),
        }
    }
}

/// Which program "Open / Edit externally" uses (#553).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenWith {
    /// Viewing: the OS default app. Editing: the editor from Settings › SFTP,
    /// else the OS default app.
    Default,
    /// A program picked for this file only.
    Program(String),
    /// Windows: ask with the system "Open with" dialog for the downloaded
    /// copy, which lists the apps registered for its extension.
    Choose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownloadConflict {
    /// Nothing was there when the caller checked. The worker re-checks right
    /// before writing and applies the configured policy if a file appeared in
    /// the meantime, so a race can never silently truncate a file the user
    /// never saw.
    Absent,
    Replace,
    KeepBoth,
    /// Refuse instead of overwriting: the download fails if the target exists.
    /// Kept out of the UI path, which always asks; automation tools use it.
    Fail,
}

/// Duplicate-target decision for an upload, resolved by the UI (which can
/// prompt) and re-checked by the worker against the live server state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadDecision {
    /// No conflict was seen by the caller; the worker applies the configured
    /// policy if the target turns out to exist.
    Proceed,
    /// The target existed and the user / policy chose to replace it.
    Overwrite,
    /// The target existed and the user / policy chose to keep both copies.
    KeepBoth,
    /// The target existed and the user / policy chose to skip the upload.
    Skip,
}

/// Duplicate-target policy for transfers, chosen from settings. `Ask` keeps the
/// interactive prompt; the others resolve automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DedupPolicy {
    Ask,
    Overwrite,
    Skip,
    Rename,
}

/// Per-session SFTP transfer-queue tuning, snapshotted from the global config
/// when the worker spawns. Automation callers use [`SftpQueueConfig::default`]
/// (unlimited, sequential-ish).
#[derive(Clone, Debug)]
pub struct SftpQueueConfig {
    /// Max concurrent transfer tasks (1..=4).
    pub concurrency: u32,
    /// Per-transfer rate limit in KiB/s (0 = unlimited).
    pub rate_limit_kbps: u32,
    /// Duplicate-target policy.
    pub dedup: DedupPolicy,
    /// Preserve file mtimes across transfer.
    pub preserve_mtime: bool,
}

impl Default for SftpQueueConfig {
    fn default() -> Self {
        Self {
            concurrency: 2,
            rate_limit_kbps: 0,
            dedup: DedupPolicy::Ask,
            preserve_mtime: false,
        }
    }
}

/// `name` with a ` (n)` suffix before its extension: `a.txt` + 1 → `a (1).txt`,
/// `dir` + 2 → `dir (2)`. Used for "keep both" uploads.
pub(crate) fn numbered_name(name: &str, n: u32) -> String {
    match name.rfind('.') {
        // A leading dot (`.bashrc`) and a trailing one (`a.`) are not
        // extensions, so those names get the suffix at the very end.
        Some(dot) if dot > 0 && dot + 1 < name.len() => {
            format!("{} ({n}){}", &name[..dot], &name[dot..])
        }
        _ => format!("{name} ({n})"),
    }
}

/// Handle retained by the UI to drive a running SFTP worker.
pub struct SftpHandle {
    pub commands: UnboundedSender<SftpCommand>,
    pub join: JoinHandle<()>,
}

pub(crate) type SftpHandles = Arc<Mutex<HashMap<String, SftpHandle>>>;

/// Last terminal cwd followed by each SFTP panel.
pub(crate) type SftpLastCwd = Arc<Mutex<HashMap<String, String>>>;

#[cfg(test)]
mod tests {
    use super::numbered_name;

    #[test]
    fn keep_both_names_go_before_the_extension() {
        assert_eq!(numbered_name("a.txt", 1), "a (1).txt");
        assert_eq!(numbered_name("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered_name("dir", 1), "dir (1)");
        // A leading dot is not an extension; neither is a trailing one.
        assert_eq!(numbered_name(".bashrc", 3), ".bashrc (3)");
        assert_eq!(numbered_name("a.", 1), "a. (1)");
        assert_eq!(numbered_name("report (1).pdf", 1), "report (1) (1).pdf");
    }
}
