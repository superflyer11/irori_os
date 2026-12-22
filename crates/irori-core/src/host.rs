//! The extension host: starts built-in extensions, feeds what they say into the core, and restarts
//! them when they fail (`docs/specs/protocols.md` §3). A package marked `inbound` is not started.
//! Its program dials in, and the same messages cross that socket (`docs/specs/api.md`).

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use irori_protocol::Builtin;
use irori_protocol::host::{HostEnd, Op, Reports, connect};
use irori_protocol::{
    ExtProcess, FromExt, IncomingAction, IncomingCall, MAX_LINE, ProcessGroup, ToExt, spawn,
};

use crate::engine::EngineLink;
use std::collections::BTreeSet;

use irori_types::{
    EntityKind, ExtensionId, ExtensionManifest, ExtensionSettings, PackagePath, ProtocolId,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

use crate::{Core, ExtensionStatus};

/// Supervision timings. The defaults are the spec's; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Wait before the first restart; doubles after each failure.
    pub first_retry: Duration,
    /// The longest wait between restarts.
    pub max_retry: Duration,
    /// Running this long resets the wait to `first_retry`.
    pub healthy_after: Duration,
    /// How long a protocol gets to finish after being told to stop.
    pub stop_grace: Duration,
    /// How often a process that answers pings is pinged.
    pub ping_every: Duration,
    /// How long a process that answers pings may say nothing, pongs included, before it's taken
    /// for hung, its entities are marked unavailable and it's restarted.
    pub quiet_for: Duration,
}

impl Timing {
    /// The longest any single timing may be. Keeps every computed time (e.g. `retry_at`)
    /// representable, so a status never claims "no retry" while a retry is scheduled.
    pub const MAX: Duration = Duration::from_secs(24 * 60 * 60);

    fn validate(&self) -> Result<(), String> {
        let named = [
            ("first_retry", self.first_retry),
            ("max_retry", self.max_retry),
            ("healthy_after", self.healthy_after),
            ("stop_grace", self.stop_grace),
            ("ping_every", self.ping_every),
            ("quiet_for", self.quiet_for),
        ];
        if let Some((name, _)) = named.iter().find(|(_, d)| *d > Self::MAX) {
            return Err(format!("timing: {name} must be at most 24 hours"));
        }
        if self.first_retry.is_zero() || self.first_retry > self.max_retry {
            return Err("timing: first_retry must be above zero and at most max_retry".into());
        }
        if self.ping_every.is_zero() || self.ping_every >= self.quiet_for {
            return Err("timing: ping_every must be above zero and below quiet_for".into());
        }
        Ok(())
    }
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            first_retry: Duration::from_secs(1),
            max_retry: Duration::from_secs(5 * 60),
            healthy_after: Duration::from_secs(10 * 60),
            stop_grace: Duration::from_secs(5),
            ping_every: Duration::from_secs(30),
            quiet_for: Duration::from_secs(90),
        }
    }
}

/// Runs extensions until [`ExtensionHost::shutdown`].
#[derive(Clone, Debug)]
pub struct ExtensionHost {
    inner: Arc<HostInner>,
}

struct HostInner {
    core: Core,
    timing: Timing,
    stop: watch::Sender<bool>,
    packages_dir: PathBuf,
    running: std::sync::Mutex<BTreeMap<ExtensionId, Running>>,
    /// Inbound extensions, keyed by id. Empty for a process Irori starts itself.
    inbound: std::sync::Mutex<BTreeMap<ExtensionId, Door>>,
    /// The packages being installed, updated or uninstalled right now, each held by a
    /// [`PackageClaim`].
    work: std::sync::Mutex<BTreeMap<ExtensionId, PackageWork>>,
}

/// What is being done to an extension's package. Fetching one can take minutes (a checkout
/// builds it), so whoever asks again, from another tab or after a reload, is told it's underway
/// instead of starting a second copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageWork {
    Installing,
    Updating,
    Uninstalling,
}

impl PackageWork {
    /// How the catalog says it: `installing`, `updating` or `uninstalling`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installing => "installing",
            Self::Updating => "updating",
            Self::Uninstalling => "uninstalling",
        }
    }
}

/// Held for as long as one extension's package is being installed, updated or uninstalled.
/// Dropping it, however the work ended, says it's over.
#[derive(Debug)]
#[must_use = "the claim ends when it is dropped"]
pub struct PackageClaim {
    inner: Arc<HostInner>,
    id: ExtensionId,
}

impl Drop for PackageClaim {
    fn drop(&mut self) {
        self.inner
            .work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

/// Why a claim was refused: something else is being done to that package already.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Underway {
    pub id: ExtensionId,
    /// What that is.
    pub work: PackageWork,
}

impl std::fmt::Display for Underway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "`{}` is already {}; that takes a moment",
            self.id,
            self.work.as_str()
        )
    }
}

impl std::error::Error for Underway {}

/// What every staging folder's name starts with: a package being fetched, or the old one an
/// update moved aside. Neither is an id, so neither is ever started as a package.
const STAGING: &str = "download-";

/// One program's connection, in place of the child process Irori would otherwise start.
#[derive(Debug)]
pub struct InboundLink {
    /// What the program sends.
    pub incoming: mpsc::Receiver<FromExt>,
    /// What Irori sends back.
    pub outgoing: mpsc::Sender<ToExt>,
}

/// Whether an inbound extension is waiting for its program or already talking to one.
enum Door {
    Waiting(oneshot::Sender<InboundLink>),
    Connected,
}

/// Clears a live connection when the pump ends, including when the supervisor task is dropped.
/// A door that has gone back to waiting is left alone, so a new connection isn't wiped by the
/// old one finishing.
struct EndConnection<'a> {
    inner: &'a HostInner,
    id: &'a ExtensionId,
}

impl Drop for EndConnection<'_> {
    fn drop(&mut self) {
        self.inner.note_disconnected(self.id);
    }
}

struct Running {
    removed: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for HostInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostInner")
            .field("packages_dir", &self.packages_dir)
            .finish_non_exhaustive()
    }
}

impl HostInner {
    fn offer(&self, id: &ExtensionId, link: InboundLink) -> Result<(), String> {
        let mut doors = self
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match doors.remove(id) {
            Some(Door::Waiting(sender)) => {
                // Sent while the door is still held, so a supervisor that gives up
                // between the take and the send cannot leave the door Connected.
                if sender.send(link).is_err() {
                    return Err(format!("`{id}` stopped waiting to connect"));
                }
                doors.insert(id.clone(), Door::Connected);
                Ok(())
            }
            Some(Door::Connected) => {
                doors.insert(id.clone(), Door::Connected);
                Err(format!("`{id}` is already connected"))
            }
            None => Err(self.why_not_inbound(id)),
        }
    }

    fn why_not_inbound(&self, id: &ExtensionId) -> String {
        match read_package_manifest(&self.packages_dir.join(id.as_str())) {
            Ok(manifest) if !manifest.extension.inbound => {
                format!("`{id}` is started by Irori; it does not connect remotely")
            }
            Ok(_) | Err(_) => format!("there is no extension `{id}` waiting to connect"),
        }
    }

    fn arm(&self, id: &ExtensionId, sender: oneshot::Sender<InboundLink>) {
        self.inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), Door::Waiting(sender));
    }

    /// Drops whatever is there: a wait that was given up, or a connection whose link
    /// was handed over and then discarded.
    fn abandon(&self, id: &ExtensionId) {
        self.inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
    }

    /// A live connection ended. A door that is waiting again belongs to the next try.
    fn note_disconnected(&self, id: &ExtensionId) {
        let mut doors = self
            .inbound
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(doors.get(id), Some(Door::Connected)) {
            doors.remove(id);
        }
    }
}

/// Why an extension wasn't uninstalled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRemoved {
    /// It couldn't undo what it changed outside Irori (its manifest says `tidies_up`), and says
    /// why. Uninstalling it anyway leaves that as it is.
    NotUndone(String),
    /// Removing it failed.
    Failed(String),
}

impl std::fmt::Display for NotRemoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotUndone(why) | Self::Failed(why) => f.write_str(why),
        }
    }
}

impl ExtensionHost {
    /// Starts every built-in, each supervised in its own task. Fails if two share an id.
    pub fn start(core: &Core, builtins: Vec<Builtin>, timing: Timing) -> Result<Self, String> {
        Self::start_with_packages(core, builtins, timing, PathBuf::new())
    }

    /// Starts built-ins and any packages already installed under `packages_dir`.
    pub fn start_with_packages(
        core: &Core,
        builtins: Vec<Builtin>,
        timing: Timing,
        packages_dir: PathBuf,
    ) -> Result<Self, String> {
        timing.validate()?;
        let mut ids: Vec<&ExtensionId> =
            builtins.iter().map(|b| &b.manifest.extension.id).collect();
        ids.sort();
        if let Some(pair) = ids.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(format!("two extensions share the id `{}`", pair[0]));
        }
        let (stop, stop_rx) = watch::channel(false);
        let host = Self {
            inner: Arc::new(HostInner {
                core: core.clone(),
                timing,
                stop,
                packages_dir: packages_dir.clone(),
                running: std::sync::Mutex::default(),
                inbound: std::sync::Mutex::default(),
                work: std::sync::Mutex::default(),
            }),
        };
        for builtin in builtins {
            let id = builtin.manifest.extension.id.clone();
            let (removed, task_stop) = arm_stop(stop_rx.clone());
            let task = tokio::spawn(supervise(
                core.clone(),
                Arc::new(builtin),
                timing,
                task_stop,
            ));
            host.remember(id, removed, task);
        }
        if packages_dir.is_dir() {
            clear_staging(&packages_dir);
            for package in installed_packages(&packages_dir)? {
                // A package already on disk is never a reason to refuse to start: an id that
                // collided with a builtin because it used to be a package (helpers, before D45)
                // is now stale, and a manifest that fails to parse belongs to whoever installed
                // it, not to every other extension. Either way, this package just doesn't run.
                let Err(reason) = host.spawn_package(package.clone()) else {
                    continue;
                };
                tracing::warn!(
                    package = %package.display(),
                    %reason,
                    "not starting a package found on disk at startup"
                );
                // A directory name is only ever scanned here once it's already a valid id
                // (`installed_packages`). If nothing is running under it, this package's own
                // manifest is what's broken, not a collision — say so on the Extensions page
                // instead of the package silently vanishing into "not installed".
                if let Some(id) = package
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| ExtensionId::try_from(name).ok())
                    && !host.is_running(&id)
                {
                    core.set_status(
                        &id,
                        crate::ExtensionStatus::Failed {
                            reason,
                            retry_at: None,
                        },
                    );
                }
            }
        }
        Ok(host)
    }

    /// Copies are cheap; shutdown stops every supervisor regardless of how many handles remain.
    pub async fn shutdown(&self) {
        let _ = self.inner.stop.send(true);
        let tasks: Vec<JoinHandle<()>> = {
            let mut running = self
                .inner
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *running)
                .into_values()
                .map(|r| r.task)
                .collect()
        };
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Starts a package that has already been written under `packages_dir/<id>/`, moving it
    /// there first if it came from elsewhere. Keeps `uninstall` and the next start able to
    /// find the one directory an extension lives in.
    pub fn install_package(&self, dir: PathBuf) -> Result<ExtensionId, String> {
        let manifest = read_package_manifest(&dir)?;
        let id = manifest.extension.id.clone();
        if self.is_running(&id) {
            return Err(format!("`{id}` is already running"));
        }
        let home = self.inner.packages_dir.join(id.as_str());
        if home != dir {
            if home.exists() {
                return Err(format!("`{id}` is already installed"));
            }
            std::fs::rename(&dir, &home)
                .map_err(|e| format!("could not move {dir:?} into place: {e}"))?;
        }
        self.spawn_package(home)?;
        Ok(id)
    }

    /// Replaces an installed extension's package with the one staged in `dir` and starts it
    /// again. Nothing else is touched: its devices, its settings and what it keeps under
    /// `extension-data` are as they were, which is the difference from uninstalling and
    /// installing again.
    ///
    /// What the old package had and the new one doesn't is carried over. That is what the
    /// extension fetched for itself once it ran (Zigbee's Node.js and Zigbee2MQTT), which
    /// would otherwise be downloaded again on every update.
    pub async fn update_package(&self, dir: PathBuf) -> Result<ExtensionId, String> {
        let manifest = read_package_manifest(&dir)?;
        let id = manifest.extension.id.clone();
        let home = self.inner.packages_dir.join(id.as_str());
        if !home.is_dir() {
            return Err(format!("`{id}` is not installed"));
        }
        let task = {
            let mut running = self
                .inner
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            running.remove(&id).map(|r| {
                let _ = r.removed.send(true);
                r.task
            })
        };
        if let Some(task) = task {
            let _ = task.await;
        }
        // Out of the way under a name that's never read as a package, so a failure halfway
        // leaves the old one to put back.
        let old = dir.with_extension("old");
        std::fs::rename(&home, &old)
            .map_err(|e| format!("could not move the old {} aside: {e}", home.display()))?;
        if let Err(e) = std::fs::rename(&dir, &home) {
            let _ = std::fs::rename(&old, &home);
            let _ = self.spawn_package(home);
            return Err(format!("could not move {dir:?} into place: {e}"));
        }
        // Kept for the next start to finish when something couldn't be moved, rather than
        // deleted with it still inside.
        match carry_over(&old, &home) {
            Ok(()) => {
                let _ = std::fs::remove_dir_all(&old);
            }
            Err(error) => tracing::warn!(
                extension = %id,
                %error,
                "could not carry everything over from the old version; trying again at the next start"
            ),
        }
        self.spawn_package(home)?;
        Ok(id)
    }

    /// Stops the extension, removes its devices, forgets it, and deletes its package directory.
    /// One whose manifest says `tidies_up` is asked to undo what it changed outside Irori first.
    /// If it can't, nothing is removed and [`NotRemoved::NotUndone`] says why, unless `anyway`:
    /// then it's removed all the same, and what it couldn't undo stays as it is out there (the
    /// owner was told what, by the refusal they chose to override).
    pub async fn uninstall(&self, id: &ExtensionId, anyway: bool) -> Result<(), NotRemoved> {
        if let Err(why) = self.inner.core.tidy_up(id).await {
            if !anyway {
                return Err(NotRemoved::NotUndone(why));
            }
            tracing::warn!(extension = %id, %why, "removed anyway, without undoing what it changed outside Irori");
        }
        self.remove(id).await.map_err(NotRemoved::Failed)
    }

    /// The removal itself, once tidying up is done or skipped.
    async fn remove(&self, id: &ExtensionId) -> Result<(), String> {
        let task = {
            let mut running = self
                .inner
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            running.remove(id).map(|r| {
                let _ = r.removed.send(true);
                r.task
            })
        };
        if let Some(task) = task {
            let _ = task.await;
        }
        let protocol = ProtocolId::try_from(id.as_str()).map_err(|e| e.to_string())?;
        self.inner.core.remove_protocol(&protocol);
        self.inner.core.clear_extension_storage(id);
        self.inner.core.forget_log(id);
        self.inner.core.forget_extension(id);
        let dir = self.inner.packages_dir.join(id.as_str());
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir)
                .map_err(|e| format!("could not delete {}: {e}", dir.display()))?;
        }
        // An old version an update kept because it couldn't carry everything over would be
        // put back at the next start, as if that update had stopped halfway: the extension
        // just uninstalled would come back. It goes too.
        remove_old_versions(&self.inner.packages_dir, id)
    }

    pub fn packages_dir(&self) -> &Path {
        &self.inner.packages_dir
    }

    /// A new, empty folder under `packages_dir` to fetch a package into, out of the way of any
    /// live one until [`Self::install_package`] or [`Self::update_package`] moves it into place.
    /// It's made here, so two fetches started at the same moment never get the same one.
    pub fn new_stage(&self) -> Result<PathBuf, String> {
        let dir = &self.inner.packages_dir;
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        for n in 0u32.. {
            let name = if n == 0 {
                format!("{STAGING}{nanos}")
            } else {
                format!("{STAGING}{nanos}-{n}")
            };
            let stage = dir.join(name);
            match std::fs::create_dir(&stage) {
                Ok(()) => return Ok(stage),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", stage.display())),
            }
        }
        Err(format!("no free folder to fetch into in {}", dir.display()))
    }

    /// Claims `id`'s package for `work` until the claim is dropped. Refused while anything else
    /// is being done to it, so the same package is never fetched twice at once, nor removed
    /// while it's being put in place.
    pub fn claim(&self, id: &ExtensionId, work: PackageWork) -> Result<PackageClaim, Underway> {
        let mut busy = self
            .inner
            .work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&underway) = busy.get(id) {
            return Err(Underway {
                id: id.clone(),
                work: underway,
            });
        }
        busy.insert(id.clone(), work);
        Ok(PackageClaim {
            inner: self.inner.clone(),
            id: id.clone(),
        })
    }

    /// What is being done to each package right now.
    pub fn work(&self) -> BTreeMap<ExtensionId, PackageWork> {
        self.inner
            .work
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Whether a token may be issued for `id`: the package is installed and connects in.
    /// A parse error is returned as itself.
    pub fn connects_in(&self, id: &ExtensionId) -> Result<(), String> {
        let manifest = read_package_manifest(&self.inner.packages_dir.join(id.as_str()))?;
        if !manifest.extension.inbound {
            return Err(format!(
                "`{id}` is started by Irori; it does not connect remotely"
            ));
        }
        Ok(())
    }

    /// Hands a connected program to the supervisor that is waiting for it.
    pub fn offer_inbound(&self, id: &ExtensionId, link: InboundLink) -> Result<(), String> {
        self.inner.offer(id, link)
    }

    fn is_running(&self, id: &ExtensionId) -> bool {
        self.inner
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id)
    }

    fn remember(&self, id: ExtensionId, removed: watch::Sender<bool>, task: JoinHandle<()>) {
        self.inner
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, Running { removed, task });
    }

    fn spawn_package(&self, dir: PathBuf) -> Result<(), String> {
        let manifest = read_package_manifest(&dir)?;
        let id = manifest.extension.id.clone();
        if self.is_running(&id) {
            return Err(format!("two extensions share the id `{id}`"));
        }
        let (removed, stop) = arm_stop(self.inner.stop.subscribe());
        let task = tokio::spawn(supervise_package(
            Arc::clone(&self.inner),
            dir,
            manifest,
            stop,
        ));
        self.remember(id, removed, task);
        Ok(())
    }
}

fn arm_stop(mut global: watch::Receiver<bool>) -> (watch::Sender<bool>, watch::Receiver<bool>) {
    let (removed_tx, mut removed_rx) = watch::channel(false);
    let (local_tx, local_rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = global.wait_for(|stop| *stop) => {}
            _ = removed_rx.wait_for(|stop| *stop) => {}
        }
        let _ = local_tx.send(true);
    });
    (removed_tx, local_rx)
}

#[derive(Debug)]
enum Outcome {
    /// We told it to stop.
    Stopped,
    /// Its settings changed, so it was stopped to be started again with them.
    Reconfigured,
    /// A person turned it off.
    Disabled,
    /// It ended on its own; why.
    Ended(String),
}

/// Resolves once this extension's settings are no longer `started_with`. Only its own table
/// counts: another extension's key arriving is no reason to restart this one.
async fn settings_changed(
    settings: &mut watch::Receiver<ExtensionSettings>,
    extension: &ExtensionId,
    started_with: &serde_json::Value,
) {
    if settings
        .wait_for(|all| &all.of(extension) != started_with)
        .await
        .is_err()
    {
        // The core is gone, and with it any chance of new settings.
        std::future::pending::<()>().await;
    }
}

/// Where an extension may keep what has to outlive the package: `$DATA/extension-data/<id>`,
/// alongside `$DATA/extensions/<id>` rather than inside it.
///
/// Uninstalling deletes the package directory whole, so anything an extension wrote there is
/// gone — which for a package that only holds a manifest and a binary is right, and for the state
/// underneath one is not. Zigbee is the case that makes it obvious: Zigbee2MQTT's network key and
/// pairing table live in a directory of its own, and losing them means every paired device is
/// stranded and has to be re-paired by hand. An upgrade, which today is an uninstall and a
/// reinstall, would cost the whole network.
///
/// The extension learns of it as `IRORI_EXTENSION_DATA` (`docs/specs/protocols.md` §5).
fn state_dir(package_dir: &Path) -> PathBuf {
    match package_dir.parent().and_then(Path::parent) {
        // `$DATA/extensions/<id>` → `$DATA/extension-data/<id>`.
        Some(data) => data.join("extension-data").join(
            package_dir
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("unknown")),
        ),
        // No layout to hang it off — a package somewhere unusual, which is only the case in
        // tests. Beside the package rather than nowhere.
        None => package_dir.with_extension("data"),
    }
}

/// How much of one stderr line to hold before handing it off and reading on.
///
/// Longer than a line the core keeps. Past this, a child that never writes a newline would
/// grow the buffer without bound and eventually stop being read — the same hang a full pipe
/// causes. The extra bytes are still drained; they just become more than one stored line.
const STDERR_LINE_CAP: usize = 8192;

/// Reads an extension's stderr for as long as it runs, keeping the tail in the core and echoing
/// each line to Irori's own log.
///
/// This task existing is not optional. The pipe is what `spawn` gives the host in place of
/// inheriting stderr, and a pipe nobody reads fills up: the extension then blocks on its own next
/// line of output, and for anything as chatty as Zigbee2MQTT that is a hang within seconds.
///
/// Bytes, not `BufRead::lines`: that stops at the first sequence that isn't UTF-8 and treats it
/// as the end of the stream. An extension can emit arbitrary bytes (a coloured log, a binary
/// complaint). One bad line must not end the read, or everything after it sits in the pipe until
/// the pipe fills and the child blocks.
///
/// A line is kept whatever the extension's own exit status turns out to be. Most of the time
/// nothing reads it; the point is the times something has gone wrong, when this is the only
/// account of what.
async fn keep_what_it_says(
    core: Core,
    extension: ExtensionId,
    stderr: impl tokio::io::AsyncRead + Unpin,
) {
    use tokio::io::AsyncReadExt as _;

    let mut stderr = tokio::io::BufReader::new(stderr);
    let mut pending = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => {
                remember_stderr(&core, &extension, &pending);
                return;
            }
            Ok(n) => {
                pending.extend_from_slice(&chunk[..n]);
                while let Some(at) = pending.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = pending.drain(..=at).collect();
                    remember_stderr(&core, &extension, &line);
                }
                if pending.len() > STDERR_LINE_CAP {
                    remember_stderr(&core, &extension, &pending);
                    pending.clear();
                }
            }
            // The pipe broke. Keep whatever arrived and stop; reading again would spin.
            Err(_) => {
                remember_stderr(&core, &extension, &pending);
                return;
            }
        }
    }
}

/// One chunk of stderr, lossy where the bytes aren't UTF-8, stored and echoed.
fn remember_stderr(core: &Core, extension: &ExtensionId, bytes: &[u8]) {
    let mut end = bytes.len();
    if bytes.last() == Some(&b'\n') {
        end -= 1;
    }
    if end > 0 && bytes[end - 1] == b'\r' {
        end -= 1;
    }
    if end == 0 {
        return;
    }
    let line = String::from_utf8_lossy(&bytes[..end]);
    core.log_line(extension, &line);
    // Into Irori's own log, at the level the extension gave the line when it says one — so a
    // warning reads as a warning there too — and without the colour codes and the timestamp of
    // its own, which Irori's line already has. A line that doesn't say is logged at info: most
    // of what comes through here is ordinary chatter, and a subprocess's level isn't Irori's to
    // judge.
    let line = crate::without_colour(&line);
    let (level, said) = said_at(&line);
    match level {
        Some(tracing::Level::ERROR) => tracing::error!(%extension, "{said}"),
        Some(tracing::Level::WARN) => tracing::warn!(%extension, "{said}"),
        Some(tracing::Level::DEBUG) => tracing::debug!(%extension, "{said}"),
        Some(tracing::Level::TRACE) => tracing::trace!(%extension, "{said}"),
        _ => tracing::info!(%extension, "{said}"),
    }
}

/// The level an extension's line says it was written at, and what it said: `tracing`'s own
/// shape, `2026-09-28T13:38:35.043301Z  WARN connected without authentication`, or the same
/// without the timestamp. Anything else is all message, with no level.
fn said_at(line: &str) -> (Option<tracing::Level>, &str) {
    let rest = line.trim_start();
    let rest = match rest.split_once(char::is_whitespace) {
        // A timestamp is digits and dashes up to its `T`; it's said again by Irori's own line.
        Some((first, after))
            if first.len() >= 19
                && first.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                && first.as_bytes()[4] == b'-'
                && first.contains('T') =>
        {
            after.trim_start()
        }
        _ => rest,
    };
    let Some((word, message)) = rest.split_once(char::is_whitespace) else {
        return (None, line);
    };
    let level = match word {
        "ERROR" => tracing::Level::ERROR,
        "WARN" => tracing::Level::WARN,
        "INFO" => tracing::Level::INFO,
        "DEBUG" => tracing::Level::DEBUG,
        "TRACE" => tracing::Level::TRACE,
        _ => return (None, line),
    };
    (Some(level), message.trim_start())
}

/// Waits until the stderr reader finishes, which is when the child closes the pipe.
///
/// Aborting the reader while the child can still write stops the drain: the pipe fills and the
/// child blocks on its next line. A child stuck where even `start_kill` waits (uninterruptible
/// I/O) must not stall supervision, so the wait is bounded and the reader is then aborted.
async fn finish_reading(mut reading: JoinHandle<()>) {
    tokio::select! {
        _ = &mut reading => {}
        _ = tokio::time::sleep(Duration::from_secs(2)) => reading.abort(),
    }
}

/// `reason`, with what the extension last said for itself appended when it said anything.
///
/// `exited exit status: 1` describes what the operating system observed and nothing a person can
/// act on. The extension itself almost always printed the real reason — a missing serial port, a
/// setting it couldn't parse — a moment before dying, and that is what belongs on its card.
fn with_last_words(core: &Core, extension: &ExtensionId, reason: String) -> String {
    match core.last_words(extension) {
        Some(said) if !reason.contains(&said) => format!("{reason} — {said}"),
        _ => reason,
    }
}

/// The settings an extension's own `config_schema` marks required that `settings` doesn't have,
/// in the schema's own order.
///
/// A required setting is one with no default to fall back on, so starting without it means the
/// extension's own deserialization fails and its process exits — which reaches a person as
/// `exited exit status: 1`, the real reason only in the log. Checking here turns that into
/// [`ExtensionStatus::NeedsSetup`] naming the fields, and skips the restart-with-backoff
/// entirely: no retry helps until someone fills them in.
///
/// A present-but-`null` value counts as missing — that's how settings say "unset" (§3.6).
fn missing_required(
    schema: Option<&serde_json::Value>,
    settings: &serde_json::Value,
) -> Vec<String> {
    let Some(required) = schema
        .and_then(|schema| schema.get("required"))
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    required
        .iter()
        .filter_map(serde_json::Value::as_str)
        .filter(|key| !settings.get(key).is_some_and(|value| !value.is_null()))
        .map(str::to_owned)
        .collect()
}

async fn supervise(
    core: Core,
    builtin: Arc<Builtin>,
    timing: Timing,
    mut stop: watch::Receiver<bool>,
) {
    let manifest = &builtin.manifest;
    let extension = manifest.extension.id.clone();
    for warning in manifest.warnings() {
        tracing::warn!(%extension, "{warning}");
    }
    let (Some(protocol), Some(contribution)) = (
        manifest.protocol_id(),
        manifest.contributes.protocol.first(),
    ) else {
        // `irori_protocol::builtin` only builds extensions with a protocol.
        core.set_status(&extension, ExtensionStatus::Disabled);
        return;
    };
    let kinds = contribution.entity_kinds.clone();
    // What it is, before anything about how it's doing: the UI names extensions by their own
    // name, not their id, and says what they're for when someone is choosing one.
    core.describe_extension(
        &extension,
        crate::ExtensionInfo {
            name: manifest.extension.name.clone(),
            description: manifest.extension.description.clone(),
            author: manifest.extension.author.clone(),
            license: manifest.extension.license.clone(),
            source: manifest.extension.source.clone(),
            version: manifest.extension.version.clone(),
            entity_kinds: kinds.clone(),
            iot_class: Some(contribution.iot_class),
            icon: builtin.icon.map(str::to_owned),
            config_schema: Some(builtin.config_schema.clone()),
            actions: contribution.actions.clone(),
            unpairs: contribution.unpairs,
            missing_hint: contribution.missing_hint.clone(),
            history: contribution.history,
            app: None,
            engine: false,
            answers: contribution.answers.clone(),
            tidies_up: contribution.tidies_up,
        },
    );

    if !manifest.extension.irori.matches(core.version()) {
        let reason = format!(
            "requires Irori {}, this is {}",
            manifest.extension.irori,
            core.version()
        );
        tracing::error!(%extension, "{reason}");
        core.set_status(
            &extension,
            ExtensionStatus::Failed {
                reason,
                retry_at: None,
            },
        );
        return;
    }

    let mut settings = core.extension_settings();
    let mut disabled = core.disabled_extensions();
    let mut delay = timing.first_retry;
    loop {
        // Turned off: stay off, without counting it as a failure, until it's turned back on.
        if disabled.borrow_and_update().contains(&extension) {
            core.set_status(&extension, ExtensionStatus::Disabled);
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                result = disabled.wait_for(|disabled| !disabled.contains(&extension)) => {
                    if result.is_err() {
                        return;
                    }
                    tracing::info!(%extension, "turned on; starting extension");
                    delay = timing.first_retry;
                    continue;
                }
            }
        }
        if *stop.borrow() {
            // Already stopping: don't start anything, not even the first time.
            core.set_status(&extension, ExtensionStatus::Disabled);
            return;
        }
        // Whatever the config dir says right now; a later change restarts it (below).
        let started_with = settings.borrow_and_update().of(&extension);
        let missing = missing_required(Some(&builtin.config_schema), &started_with);
        if !missing.is_empty() {
            tracing::info!(%extension, missing = %missing.join(", "), "extension needs setup");
            core.set_status(&extension, ExtensionStatus::NeedsSetup { missing });
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => {
                    core.set_status(&extension, ExtensionStatus::Disabled);
                    return;
                }
                () = settings_changed(&mut settings, &extension, &started_with) => {
                    delay = timing.first_retry;
                    continue;
                }
                Ok(_) = disabled.wait_for(|disabled| disabled.contains(&extension)) => continue,
            }
        }
        core.set_status(&extension, ExtensionStatus::Starting);
        let (mut ctx, host_end) = connect();
        // A built-in that works out values from the rest of the home reads it in-process,
        // within the scopes its manifest asks for.
        if !manifest.permissions.api.is_empty() {
            ctx.give_home(std::sync::Arc::new(crate::home_access::CoreHome {
                core: core.clone(),
                extension: extension.clone(),
                scopes: manifest.permissions.api.clone(),
            }));
        }
        // Only time spent actually running counts towards `healthy_after`; startup doesn't, and
        // a start that panics never ran at all.
        let mut running_since: Option<Instant> = None;
        // `Protocol::run` may do work before returning its future; a panic there is a crash
        // like any other, not the end of supervision.
        let reason = match catch_unwind(AssertUnwindSafe(|| {
            builtin.start(started_with.clone(), ctx)
        })) {
            Ok(Ok(run)) => {
                core.link(&protocol, host_end.calls.clone());
                core.link_action(&extension, host_end.actions.clone());
                let task = tokio::spawn(run);
                running_since = Some(Instant::now());
                core.set_status(&extension, ExtensionStatus::Running);
                tracing::info!(%extension, "extension started");

                let outcome = pump(
                    &core,
                    &extension,
                    &protocol,
                    &kinds,
                    host_end,
                    task,
                    Watching {
                        stop: &mut stop,
                        settings: &mut settings,
                        disabled: &mut disabled,
                        started_with: &started_with,
                    },
                    timing,
                )
                .await;
                core.unlink(&protocol);
                core.unlink_action(&extension);
                core.mark_unavailable(&protocol);
                core.set_waiting(&extension, Vec::new());
                core.set_unmodeled(&extension, Vec::new());
                core.set_layout(&extension, irori_types::SuggestedLayout::default());
                core.set_networks(&extension, Vec::new());
                core.set_available_actions(&extension, Vec::new());
                match outcome {
                    Outcome::Stopped => {
                        tracing::info!(%extension, "extension stopped");
                        core.set_status(&extension, ExtensionStatus::Disabled);
                        return;
                    }
                    Outcome::Disabled => {
                        tracing::info!(%extension, "turned off; extension stopped");
                        continue;
                    }
                    Outcome::Reconfigured => {
                        // Not a failure, so no backoff: somebody changed its settings and
                        // expects to see the result.
                        tracing::info!(%extension, "settings changed; restarting extension");
                        delay = timing.first_retry;
                        continue;
                    }
                    Outcome::Ended(reason) => reason,
                }
            }
            Ok(Err(reason)) => {
                // Invalid settings: retrying won't help until they change, so wait for that
                // rather than giving up for good. The reason names what's wrong, never a value.
                tracing::error!(%extension, %reason, "cannot start extension");
                core.set_status(
                    &extension,
                    ExtensionStatus::Failed {
                        reason,
                        retry_at: None,
                    },
                );
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stop| *stop) => {
                        core.set_status(&extension, ExtensionStatus::Disabled);
                        return;
                    }
                    () = settings_changed(&mut settings, &extension, &started_with) => {
                        tracing::info!(%extension, "settings changed; trying again");
                        continue;
                    }
                    // Turned off while its settings were wrong: the top of the loop says so.
                    Ok(_) = disabled.wait_for(|disabled| disabled.contains(&extension)) => {
                        continue;
                    }
                }
            }
            Err(payload) => format!("crashed while starting: {}", panic_message(payload)),
        };
        if running_since.is_some_and(|since| since.elapsed() >= timing.healthy_after) {
            delay = timing.first_retry;
        }
        let retry_at = core
            .now()
            .as_jiff()
            .checked_add(delay)
            .ok()
            .map(irori_types::Timestamp::from_jiff);
        tracing::error!(%extension, %reason, retry_in_secs = delay.as_secs_f64(), "extension failed; restarting it");
        core.set_status(&extension, ExtensionStatus::Failed { reason, retry_at });
        tokio::select! {
            // Stop first: when the wait and the stop are both ready, never start it again.
            biased;
            _ = stop.wait_for(|stop| *stop) => {
                core.set_status(&extension, ExtensionStatus::Disabled);
                return;
            }
            () = settings_changed(&mut settings, &extension, &started_with) => {
                // New settings, not another crash: start again now, no backoff
                // (`docs/specs/protocols.md` §3 step 6).
                tracing::info!(%extension, "settings changed; restarting extension");
                delay = timing.first_retry;
                continue;
            }
            Ok(_) = disabled.wait_for(|disabled| disabled.contains(&extension)) => {
                continue;
            }
            () = tokio::time::sleep(delay) => {}
        }
        // Saturating: a custom `Timing` with huge delays must not overflow and end supervision.
        delay = delay.saturating_mul(2).min(timing.max_retry);
    }
}

/// What ends a running extension from outside: being told to stop, or its settings changing.
struct Watching<'a> {
    stop: &'a mut watch::Receiver<bool>,
    settings: &'a mut watch::Receiver<ExtensionSettings>,
    disabled: &'a mut watch::Receiver<BTreeSet<ExtensionId>>,
    started_with: &'a serde_json::Value,
}

/// Feeds the protocol's operations and reports into the core until it ends or we stop it.
#[allow(clippy::too_many_arguments)]
async fn pump(
    core: &Core,
    extension: &ExtensionId,
    protocol: &ProtocolId,
    kinds: &[EntityKind],
    host_end: HostEnd,
    mut task: JoinHandle<Result<(), irori_protocol::ProtocolError>>,
    watching: Watching<'_>,
    timing: Timing,
) -> Outcome {
    let Watching {
        stop,
        settings,
        disabled,
        started_with,
    } = watching;
    let HostEnd {
        mut ops,
        reports,
        calls,
        actions,
        stop: stop_protocol,
    } = host_end;
    // The core's links hold their own senders; these aren't needed.
    drop(calls);
    drop(actions);

    let why = loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => break Outcome::Stopped,
            result = &mut task => {
                drain(core, extension, protocol, kinds, &mut ops, &reports);
                return Outcome::Ended(describe_end(result));
            }
            () = settings_changed(settings, extension, started_with) => {
                break Outcome::Reconfigured;
            }
            Ok(_) = disabled.wait_for(|disabled| disabled.contains(extension)) => {
                break Outcome::Disabled;
            }
            () = serve(core, extension, protocol, kinds, &mut ops, &reports) => {}
        }
    };

    // Told to stop: let it finish within the grace period, still serving what it says.
    let _ = stop_protocol.send(true);
    let grace = tokio::time::sleep(timing.stop_grace);
    tokio::pin!(grace);
    loop {
        tokio::select! {
            biased;
            _ = &mut task => {
                // Whatever it said on its way out still counts.
                drain(core, extension, protocol, kinds, &mut ops, &reports);
                return why;
            }
            () = &mut grace => {
                tracing::warn!(%extension, "extension did not stop in time; cancelling it");
                task.abort();
                drain(core, extension, protocol, kinds, &mut ops, &reports);
                return why;
            }
            () = serve(core, extension, protocol, kinds, &mut ops, &reports) => {}
        }
    }
}

/// Applies the next thing the protocol says. Operations and state reports are taken in no
/// fixed order, so a protocol busy with one can't starve the other.
async fn serve(
    core: &Core,
    extension: &ExtensionId,
    protocol: &ProtocolId,
    kinds: &[EntityKind],
    ops: &mut mpsc::Receiver<Op>,
    reports: &Reports,
) {
    tokio::select! {
        Some(op) = ops.recv() => core.apply_op(extension, protocol, kinds, op),
        // `ready` takes nothing, so losing this race can't lose reports.
        () = reports.ready() => {
            core.apply_reports(extension, protocol, reports.drain(), reports.take_dropped());
        }
    }
}

/// Applies everything the protocol said but the core hasn't read yet.
fn drain(
    core: &Core,
    extension: &ExtensionId,
    protocol: &ProtocolId,
    kinds: &[EntityKind],
    ops: &mut mpsc::Receiver<Op>,
    reports: &Reports,
) {
    while let Ok(op) = ops.try_recv() {
        core.apply_op(extension, protocol, kinds, op);
    }
    core.apply_reports(extension, protocol, reports.drain(), reports.take_dropped());
}

fn describe_end(result: Result<Result<(), irori_protocol::ProtocolError>, JoinError>) -> String {
    match result {
        Ok(Ok(())) => "stopped unexpectedly".into(),
        Ok(Err(error)) => error.to_string(),
        Err(error) if error.is_panic() => format!("crashed: {}", panic_message(error.into_panic())),
        Err(_) => "was cancelled".into(),
    }
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panicked".into())
}

/// What a stop in the middle of fetching or updating left in `dir`. A package being fetched is
/// deleted: nothing was installed from it. The old package an update moved aside is put back
/// when the new one never took its place. When it did, what the old one had and the new one
/// doesn't is carried over first, as the update would have; the old one is deleted only once
/// that's done. One that can't be read is left alone: it may be the only copy of a package.
fn clear_staging(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        // An installed package's folder is named by its id, which is never one of these: ids
        // have no `-`. Checked anyway, so this can't delete an installed package.
        if !name.starts_with(STAGING)
            || ExtensionId::try_from(name.as_str()).is_ok()
            || !path.is_dir()
        {
            continue;
        }
        if name.ends_with(".old") {
            finish_update(dir, &path);
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => tracing::info!(
                folder = %path.display(),
                "removed what an install that stopped halfway left behind"
            ),
            Err(error) => {
                tracing::warn!(folder = %path.display(), %error, "could not remove a stale download")
            }
        }
    }
}

/// Deletes every old version of `id` an update moved aside (`download-<n>.old`). One that
/// can't be read isn't known to be `id`'s, so it stays.
fn remove_old_versions(dir: &Path, id: &ExtensionId) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let is_old = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGING) && name.ends_with(".old"));
        if is_old
            && path.is_dir()
            && read_package_manifest(&path).is_ok_and(|manifest| &manifest.extension.id == id)
        {
            std::fs::remove_dir_all(&path)
                .map_err(|e| format!("could not delete {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// The old package an update moved aside to `old`, after Irori stopped in the middle of it.
fn finish_update(dir: &Path, old: &Path) {
    let manifest = match read_package_manifest(old) {
        Ok(manifest) => manifest,
        Err(error) => {
            tracing::warn!(
                folder = %old.display(),
                %error,
                "an update stopped halfway, and the version it was replacing cannot be read; left where it is"
            );
            return;
        }
    };
    let id = &manifest.extension.id;
    let home = dir.join(id.as_str());
    if !home.exists() {
        match std::fs::rename(old, &home) {
            Ok(()) => tracing::warn!(
                extension = %id,
                "an update stopped halfway; the version it was replacing is back"
            ),
            Err(error) => tracing::warn!(
                extension = %id,
                %error,
                "an update stopped halfway, and the version it was replacing could not be put back"
            ),
        }
        return;
    }
    if let Err(error) = carry_over(old, &home) {
        tracing::warn!(
            extension = %id,
            %error,
            "an update stopped halfway, and what the old version had could not all be carried over; kept until the next start"
        );
        return;
    }
    match std::fs::remove_dir_all(old) {
        Ok(()) => tracing::info!(extension = %id, "removed the version an update replaced"),
        Err(error) => tracing::warn!(
            extension = %id,
            %error,
            "could not remove the version an update replaced"
        ),
    }
}

/// Moves into `home` whatever `old` has that `home` doesn't: what an extension fetched for
/// itself once it ran (Zigbee's Node.js and Zigbee2MQTT), which a new package doesn't bring.
/// Done again after a stop halfway, it moves what's left. Says if anything couldn't be moved.
fn carry_over(old: &Path, home: &Path) -> Result<(), String> {
    let entries = std::fs::read_dir(old).map_err(|e| format!("{}: {e}", old.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", old.display()))?;
        let kept = home.join(entry.file_name());
        if !kept.exists() {
            std::fs::rename(entry.path(), &kept)
                .map_err(|e| format!("{}: {e}", entry.path().display()))?;
        }
    }
    Ok(())
}

fn installed_packages(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut packages = Vec::new();
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        // Only a package id names a managed package. A leftover staging or download dir isn't
        // a slug, so a crash in the middle of an install can't make the next start run it.
        if ExtensionId::try_from(name).is_err() {
            continue;
        }
        let path = entry.path();
        if path.join("irori-extension.toml").is_file() {
            packages.push(path);
        }
    }
    packages.sort();
    Ok(packages)
}

fn read_package_manifest(dir: &Path) -> Result<ExtensionManifest, String> {
    let path = dir.join("irori-extension.toml");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    irori_protocol::parse_manifest(&text)
}

/// Reads and parses the JSON Schema a package's manifest names as its `config_schema`, relative
/// to `dir`. The error always names `path` — a missing file and a malformed one both come back
/// as `config schema \`<path>\`: <why>`, not left for the caller to attach the path itself.
fn load_config_schema(dir: &Path, path: &PackagePath) -> Result<serde_json::Value, String> {
    let full = dir.join(path.as_str());
    (|| -> Result<serde_json::Value, String> {
        let text = std::fs::read_to_string(&full).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    })()
    .map_err(|why| format!("config schema `{path}`: {why}"))
}

async fn supervise_package(
    host: Arc<HostInner>,
    dir: PathBuf,
    manifest: ExtensionManifest,
    mut stop: watch::Receiver<bool>,
) {
    let inbound = manifest.extension.inbound;
    let core = host.core.clone();
    let timing = host.timing;
    let extension = manifest.extension.id.clone();
    for warning in manifest.warnings() {
        tracing::warn!(%extension, "{warning}");
    }
    let contribution = manifest.contributes.protocol.first();
    // A protocol's id is its extension's (D25); an engine has no protocol, but the same id keys
    // its stored values, which is all the core uses it for there.
    let is_protocol = contribution.is_some();
    let protocol = ProtocolId::try_from(extension.as_str())
        .expect("extension ids and protocol ids share the slug format");
    let app = crate::engine::app_info(&manifest);
    if !is_protocol && !manifest.is_engine() {
        // Nothing to run: a page on its own, or only kinds this version ignores.
        let has_app = app.is_some();
        core.describe_extension(
            &extension,
            crate::ExtensionInfo {
                name: manifest.extension.name.clone(),
                description: manifest.extension.description.clone(),
                author: manifest.extension.author.clone(),
                license: manifest.extension.license.clone(),
                source: manifest.extension.source.clone(),
                version: manifest.extension.version.clone(),
                entity_kinds: Vec::new(),
                iot_class: None,
                icon: read_icon(&dir, &manifest),
                config_schema: None,
                actions: Vec::new(),
                unpairs: false,
                missing_hint: None,
                history: false,
                app,
                engine: false,
                answers: Vec::new(),
                tidies_up: false,
            },
        );
        if !has_app {
            core.set_status(&extension, crate::ExtensionStatus::Disabled);
            return;
        }
        core.set_status(&extension, crate::ExtensionStatus::Running);
        let _ = stop.wait_for(|stop| *stop).await;
        core.set_status(&extension, crate::ExtensionStatus::Disabled);
        return;
    }
    // A program that dials in has no command. One Irori starts must name one.
    let run = if inbound {
        None
    } else {
        let Some(run) = manifest.run_command().cloned() else {
            let reason = "external packages need `run.command` in the manifest".to_owned();
            tracing::error!(%extension, "{reason}");
            core.set_status(
                &extension,
                crate::ExtensionStatus::Failed {
                    reason,
                    retry_at: None,
                },
            );
            return;
        };
        Some(run)
    };
    let kinds = contribution
        .map(|contribution| contribution.entity_kinds.clone())
        .unwrap_or_default();
    let icon = read_icon(&dir, &manifest);
    let config_schema = match manifest
        .extension
        .config_schema
        .as_ref()
        .map(|path| load_config_schema(&dir, path))
        .transpose()
    {
        Ok(schema) => schema,
        Err(reason) => {
            // A schema the manifest itself names but that's missing or malformed isn't a package
            // to run with settings quietly unchecked and its form quietly hidden — that skips the
            // required-setting check below and only surfaces once the package's own
            // deserialization fails. Reject it up front instead, the same as `run.command`
            // missing above.
            tracing::error!(%extension, "{reason}");
            core.set_status(
                &extension,
                crate::ExtensionStatus::Failed {
                    reason,
                    retry_at: None,
                },
            );
            return;
        }
    };
    // Kept for the required-settings check each time round the loop below, as well as described.
    let schema = config_schema.clone();
    core.describe_extension(
        &extension,
        crate::ExtensionInfo {
            name: manifest.extension.name.clone(),
            description: manifest.extension.description.clone(),
            author: manifest.extension.author.clone(),
            license: manifest.extension.license.clone(),
            source: manifest.extension.source.clone(),
            version: manifest.extension.version.clone(),
            entity_kinds: kinds.clone(),
            iot_class: contribution.map(|contribution| contribution.iot_class),
            icon,
            config_schema,
            actions: contribution
                .map(|contribution| contribution.actions.clone())
                .unwrap_or_default(),
            unpairs: contribution.is_some_and(|contribution| contribution.unpairs),
            missing_hint: contribution.and_then(|contribution| contribution.missing_hint.clone()),
            history: contribution.is_some_and(|contribution| contribution.history),
            app: app.clone(),
            engine: manifest.is_engine(),
            answers: contribution
                .map(|contribution| contribution.answers.clone())
                .unwrap_or_default(),
            tidies_up: contribution.is_some_and(|contribution| contribution.tidies_up),
        },
    );

    if !manifest.extension.irori.matches(core.version()) {
        let reason = format!(
            "requires Irori {}, this is {}",
            manifest.extension.irori,
            core.version()
        );
        tracing::error!(%extension, "{reason}");
        core.set_status(
            &extension,
            crate::ExtensionStatus::Failed {
                reason,
                retry_at: None,
            },
        );
        return;
    }

    let mut settings = core.extension_settings();
    let mut disabled = core.disabled_extensions();
    let mut delay = timing.first_retry;
    loop {
        if disabled.borrow_and_update().contains(&extension) {
            core.set_status(&extension, crate::ExtensionStatus::Disabled);
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => return,
                result = disabled.wait_for(|disabled| !disabled.contains(&extension)) => {
                    if result.is_err() {
                        return;
                    }
                    delay = timing.first_retry;
                    continue;
                }
            }
        }
        if *stop.borrow() {
            core.set_status(&extension, crate::ExtensionStatus::Disabled);
            return;
        }
        let started_with = settings.borrow_and_update().of(&extension);
        let missing = missing_required(schema.as_ref(), &started_with);
        if !missing.is_empty() {
            tracing::info!(%extension, missing = %missing.join(", "), "extension needs setup");
            core.set_status(&extension, crate::ExtensionStatus::NeedsSetup { missing });
            tokio::select! {
                biased;
                _ = stop.wait_for(|stop| *stop) => {
                    core.set_status(&extension, crate::ExtensionStatus::Disabled);
                    return;
                }
                () = settings_changed(&mut settings, &extension, &started_with) => {
                    delay = timing.first_retry;
                    continue;
                }
                Ok(_) = disabled.wait_for(|disabled| disabled.contains(&extension)) => continue,
            }
        }
        let (mut link, baseline) = if inbound {
            let ready = match wait_for_program(
                &host,
                &core,
                &extension,
                &mut stop,
                &mut settings,
                &mut disabled,
            )
            .await
            {
                Arrival::Stop => return,
                Arrival::Again => continue,
                Arrival::Ready(ready) => ready,
            };
            if ready
                .outgoing
                .send(ToExt::Hello {
                    settings: ready.started_with.clone(),
                    // The websocket has pings of its own.
                    pings: false,
                })
                .await
                .is_err()
            {
                tracing::info!(%extension, "the program hung up before hello");
                host.note_disconnected(&extension);
                continue;
            }
            (
                Link {
                    outgoing: Outgoing::Inbound(ready.outgoing),
                    incoming: Incoming::Inbound(ready.incoming),
                    child: None,
                    group: None,
                    reading: None,
                },
                ready.started_with,
            )
        } else {
            core.set_status(&extension, crate::ExtensionStatus::Starting);
            let env = crate::engine::process_env(&core, &manifest);
            let run = run
                .as_ref()
                .expect("a package Irori starts has a run command");
            let (proc, stderr) = match spawn(&dir, &state_dir(&dir), run, &env) {
                Ok(started) => started,
                Err(reason) => {
                    tracing::error!(%extension, %reason, "cannot start extension");
                    core.set_status(
                        &extension,
                        crate::ExtensionStatus::Failed {
                            reason,
                            retry_at: None,
                        },
                    );
                    tokio::select! {
                        biased;
                        _ = stop.wait_for(|stop| *stop) => return,
                        () = settings_changed(&mut settings, &extension, &started_with) => continue,
                        Ok(_) = disabled.wait_for(|disabled| disabled.contains(&extension)) => {
                            continue;
                        }
                    }
                }
            };
            // Started before the first word is sent, and kept for exactly as long as this child
            // lives: the pipe has to be read continuously or it fills and the extension blocks on
            // its own next line of output.
            let reading = tokio::spawn(keep_what_it_says(core.clone(), extension.clone(), stderr));
            let ExtProcess {
                mut child,
                stdin,
                stdout,
                mut group,
            } = proc;
            let mut stdin = stdin;
            let incoming = Incoming::Process(Reader::spawn(stdout));
            // The hello is written here, so a process that can't take it fails now; what follows
            // goes through the writer's queue.
            let hello = ToExt::Hello {
                settings: started_with.clone(),
                pings: true,
            };
            if let Err(reason) = ExtProcess::send_on(&mut stdin, &hello).await {
                tracing::error!(%extension, %reason, "cannot talk to extension");
                group.kill();
                let _ = child.start_kill();
                finish_reading(reading).await;
                core.set_status(
                    &extension,
                    crate::ExtensionStatus::Failed {
                        reason: with_last_words(&core, &extension, reason),
                        retry_at: None,
                    },
                );
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stop| *stop) => return,
                    () = tokio::time::sleep(delay) => {}
                }
                delay = delay.saturating_mul(2).min(timing.max_retry);
                continue;
            }
            (
                Link {
                    outgoing: Outgoing::Process(writer(stdin)),
                    incoming,
                    child: Some(child),
                    group: Some(group),
                    reading: Some(reading),
                },
                started_with.clone(),
            )
        };

        let (calls_tx, mut calls_rx) = mpsc::channel(64);
        let (actions_tx, mut actions_rx) = mpsc::channel(64);
        if is_protocol {
            core.link(&protocol, calls_tx);
            core.link_action(&extension, actions_tx);
        }
        let mut engine = EngineLink::new(&manifest);
        if manifest.is_engine() && app.is_some() {
            core.link_app(&extension, engine.app_sender());
        }
        core.set_status(&extension, crate::ExtensionStatus::Running);
        if inbound {
            tracing::info!(%extension, "extension connected");
        } else {
            tracing::info!(%extension, "extension started");
        }
        let mut live = Live {
            core: &core,
            extension: &extension,
            protocol: &protocol,
            kinds: &kinds,
            engine: &mut engine,
            calls: &mut calls_rx,
            actions: &mut actions_rx,
        };
        let outcome = if inbound {
            // Dropping this when the pump ends, including if the task is cancelled, clears a
            // door left Connected. A process has no door, so it doesn't need one.
            let _end = EndConnection {
                inner: host.as_ref(),
                id: &extension,
            };
            drive(
                &mut live,
                &mut stop,
                &mut settings,
                &mut disabled,
                &baseline,
                &mut link,
                None,
            )
            .await
        } else {
            drive(
                &mut live,
                &mut stop,
                &mut settings,
                &mut disabled,
                &baseline,
                &mut link,
                Some(timing),
            )
            .await
        };
        core.unlink_app(&extension);
        if is_protocol {
            core.unlink(&protocol);
            core.unlink_action(&extension);
            core.mark_unavailable(&protocol);
        }
        core.set_waiting(&extension, Vec::new());
        core.set_unmodeled(&extension, Vec::new());
        core.set_layout(&extension, irori_types::SuggestedLayout::default());
        core.set_networks(&extension, Vec::new());
        core.set_available_actions(&extension, Vec::new());
        // The pump already asked a process to stop, and may have killed it. Say it once more
        // on the way out. A program that dialed in only hears it here: there is nothing to kill.
        link.outgoing.stop().await;
        // The whole group, whether the extension is still running, was killed, or exited by
        // itself: a crash leaves what it started running, holding a dongle or a port the
        // restarted extension needs (issue #101).
        if let Some(group) = link.group.as_mut() {
            group.kill();
        }
        if let Some(child) = link.child.as_mut() {
            let _ = child.start_kill();
        }
        if let Some(reading) = link.reading {
            // Until the pipe closes, not merely until we asked the process to die: the last lines
            // are often still in the pipe, and aborting the reader here would discard them and
            // stop the drain while the child can still be writing.
            finish_reading(reading).await;
        }
        match outcome {
            Outcome::Stopped => {
                tracing::info!(%extension, "extension stopped");
                core.set_status(&extension, crate::ExtensionStatus::Disabled);
                return;
            }
            Outcome::Disabled if inbound => {
                tracing::info!(%extension, "turned off; extension disconnected");
                continue;
            }
            Outcome::Disabled => {
                tracing::info!(%extension, "turned off; extension stopped");
                continue;
            }
            Outcome::Reconfigured if inbound => {
                tracing::info!(%extension, "settings changed; waiting for the program again");
                continue;
            }
            Outcome::Reconfigured => {
                tracing::info!(%extension, "settings changed; restarting extension");
                delay = timing.first_retry;
                continue;
            }
            Outcome::Ended(reason) if inbound => {
                tracing::info!(%extension, %reason, "extension disconnected; waiting for it again");
                continue;
            }
            Outcome::Ended(reason) => {
                // What the operating system saw, plus what the extension itself said about it:
                // `exited exit status: 1` alone is not something anyone can act on.
                let reason = with_last_words(&core, &extension, reason);
                tracing::error!(%extension, %reason, "extension failed; restarting it");
                let retry_at = core
                    .now()
                    .as_jiff()
                    .checked_add(delay)
                    .ok()
                    .map(irori_types::Timestamp::from_jiff);
                core.set_status(
                    &extension,
                    crate::ExtensionStatus::Failed { reason, retry_at },
                );
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stop| *stop) => {
                        core.set_status(&extension, crate::ExtensionStatus::Disabled);
                        return;
                    }
                    () = settings_changed(&mut settings, &extension, &started_with) => {
                        delay = timing.first_retry;
                        continue;
                    }
                    Ok(_) = disabled.wait_for(|disabled| disabled.contains(&extension)) => continue,
                    () = tokio::time::sleep(delay) => {}
                }
                delay = delay.saturating_mul(2).min(timing.max_retry);
            }
        }
    }
}

/// Words the host sends, whether they go down a process's stdin or out to a program that dialed in.
/// Both are queues: a process's words are written by a task of their own ([`writer`]), so a
/// process that has stopped reading holds up that task, not the loop that hears it.
enum Outgoing {
    Process(mpsc::Sender<ToExt>),
    Inbound(mpsc::Sender<ToExt>),
}

/// Words waiting to be written to a process. Full, a write from `drive` waits for room, under
/// the same deadline a write to the pipe itself had; the queue never grows past this.
const WRITES_WAITING: usize = 64;

/// Writes what is queued to a process's stdin, in order, until the queue closes or a write
/// fails. A write that waits on a full pipe holds up only this task.
fn writer(mut stdin: ChildStdin) -> mpsc::Sender<ToExt> {
    let (tx, mut rx) = mpsc::channel::<ToExt>(WRITES_WAITING);
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if let Err(reason) = ExtProcess::send_on(&mut stdin, &message).await {
                tracing::debug!(%reason, "stopped writing to an extension");
                return;
            }
        }
    });
    tx
}

/// Words the extension sends back.
enum Incoming {
    Process(Reader),
    Inbound(mpsc::Receiver<FromExt>),
}

/// A process's stdout, read by a task of its own that hands on whole messages (issue #91).
///
/// The host takes the next message inside a `select!`, where a call or an action can win at any
/// moment. Reading a line there isn't safe to interrupt: a message longer than one read (a
/// camera's picture, a network map) would lose its first half when another branch won, and the
/// rest wouldn't parse. A channel's `recv` loses nothing when it's interrupted, so the reading
/// happens here instead, where nothing interrupts it.
struct Reader {
    messages: mpsc::Receiver<Result<FromExt, String>>,
    task: JoinHandle<()>,
}

impl Reader {
    fn spawn(mut stdout: BufReader<ChildStdout>) -> Self {
        // Room for one message while the next is read. Full, the reader waits, the pipe fills,
        // and the extension waits on its next line, so a fast extension can't pile whole
        // messages up in the host's memory.
        let (tx, messages) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            loop {
                let message = read_message(&mut stdout).await;
                let failed = message.is_err();
                // Its first failure is its last word: whatever follows can't be trusted.
                if tx.send(message).await.is_err() || failed {
                    return;
                }
            }
        });
        Self { messages, task }
    }

    async fn take(&mut self) -> Result<FromExt, String> {
        self.messages
            .recv()
            .await
            .unwrap_or_else(|| Err("the extension stopped talking".to_owned()))
    }
}

/// What the reader says when the extension's stdout ends.
const OUTPUT_CLOSED: &str = "the extension closed its output";

/// Reads one line of an extension's stdout as a message, in the host's words when it fails.
///
/// No further than [`MAX_LINE`], the same bound the extension's side reads to: a line longer
/// than any message ends the extension rather than being held whole in the core's memory.
async fn read_message(
    stdout: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
) -> Result<FromExt, String> {
    use tokio::io::AsyncReadExt as _;
    // Bytes, so a line cut at the bound inside a character is too long rather than bad UTF-8;
    // the JSON reader checks the UTF-8 of a line that fits.
    let mut line = Vec::new();
    // One byte past the bound: the newline after a line of exactly the bound, or the first byte
    // that makes a line too long.
    match (&mut *stdout)
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut line)
        .await
    {
        Ok(0) => Err(OUTPUT_CLOSED.to_owned()),
        Ok(n) if n > MAX_LINE && line.last() != Some(&b'\n') => {
            Err(format!("a message longer than {MAX_LINE} bytes"))
        }
        Ok(_) => {
            serde_json::from_slice(line.trim_ascii()).map_err(|e| format!("invalid message: {e}"))
        }
        Err(error) => Err(error.to_string()),
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One running extension: the pipes it speaks on, and, for a process, the child, the group it
/// and what it starts run in, and its stderr.
struct Link {
    outgoing: Outgoing,
    incoming: Incoming,
    child: Option<Child>,
    group: Option<ProcessGroup>,
    reading: Option<JoinHandle<()>>,
}

impl Outgoing {
    async fn deliver(&mut self, message: ToExt) -> Result<(), String> {
        match self {
            Self::Process(outgoing) => outgoing
                .send(message)
                .await
                .map_err(|_| "the extension stopped taking its input".to_owned()),
            Self::Inbound(outgoing) => outgoing
                .send(message)
                .await
                .map_err(|_| "the program hung up".to_owned()),
        }
    }

    /// Queues `message` for a process if there is room, and never waits: what is said while it
    /// is being stopped or killed. A hung process with a full pipe would otherwise hold up its
    /// own stop (issue #172); its grace period ends it either way.
    fn offer(&self, message: ToExt) {
        let (Self::Process(outgoing) | Self::Inbound(outgoing)) = self;
        let _ = outgoing.try_send(message);
    }

    /// Says `stop`: queued without waiting to a process, which is killed if it doesn't go, and
    /// sent as before to a program that dialed in, for which it is the only word that it's over.
    async fn stop(&mut self) {
        match self {
            Self::Process(_) => self.offer(ToExt::Stop),
            Self::Inbound(_) => {
                let _ = self.deliver(ToExt::Stop).await;
            }
        }
    }
}

/// Writes `message` to the extension from `drive`, waiting at most `within` when it's set.
///
/// A process that has stopped reading fills its pipe and then its writer's queue, and a write
/// with no deadline would then wait for good: `drive` would hear nothing more and never get to
/// the check that notices the hang (issue #98). A write that waits out its deadline ends the
/// process as hung. Until the queue is full, a write doesn't wait at all.
async fn send(
    outgoing: &mut Outgoing,
    group: &mut Option<ProcessGroup>,
    child: &mut Option<Child>,
    message: ToExt,
    within: Option<Duration>,
) -> Result<(), Outcome> {
    let Some(within) = within else {
        return outgoing.deliver(message).await.map_err(Outcome::Ended);
    };
    match tokio::time::timeout(within, outgoing.deliver(message)).await {
        Ok(sent) => sent.map_err(Outcome::Ended),
        Err(_) => Err(end_hung(
            group,
            child,
            format!(
                "the extension stopped reading: a message to it waited {} s",
                within.as_secs()
            ),
        )),
    }
}

/// Ends a process taken for hung, at once. Asking it to stop would go down the same stuck
/// pipe. Its entities go unavailable and it restarts, as after a crash.
fn end_hung(
    group: &mut Option<ProcessGroup>,
    child: &mut Option<Child>,
    reason: String,
) -> Outcome {
    if let Some(group) = group.as_mut() {
        group.kill();
    }
    if let Some(child) = child.as_mut() {
        let _ = child.start_kill();
    }
    Outcome::Ended(reason)
}

/// How long one write to the extension may wait before the process is taken for hung, or
/// `None` to wait as long as it takes.
///
/// `timing` is `None` for a program that dialed in, which has the websocket's own pings.
/// `answers_pings` is false for an extension that never said it answers them: one built before
/// pings, or in another language without them. `heard_at` is when it last said anything.
fn write_deadline(
    timing: Option<Timing>,
    answers_pings: bool,
    heard_at: Instant,
) -> Option<Duration> {
    // Only for one that said it answers pings: the others behave as before.
    let timing = timing.filter(|_| answers_pings)?;
    // What's left of its quiet window: the loop hears nothing while a write waits for room in
    // the queue, so this is the same "nothing from it for `quiet_for`" the loop checks. But
    // never less than `ping_every`: a write is taken for a hang only once it has itself waited,
    // on a process that read nothing in that time. How long the process has been quiet is the
    // loop's to judge, and a write that met a briefly full queue the moment the window ran out
    // would otherwise end a process that was still reading. A hung process is so ended
    // `quiet_for` after it last spoke, or, when a write is waiting on its full queue as the window
    // ends, at most `ping_every` later.
    Some(
        timing
            .quiet_for
            .saturating_sub(heard_at.elapsed())
            .max(timing.ping_every),
    )
}

impl Incoming {
    async fn take(&mut self) -> Result<FromExt, String> {
        match self {
            Self::Process(reader) => reader.take().await,
            Self::Inbound(incoming) => incoming
                .recv()
                .await
                .ok_or_else(|| "the program hung up".to_owned()),
        }
    }
}

/// A program that dialed in, and the settings it was greeted with.
struct DialedIn {
    incoming: mpsc::Receiver<FromExt>,
    outgoing: mpsc::Sender<ToExt>,
    started_with: serde_json::Value,
}

enum Arrival {
    Stop,
    Again,
    Ready(DialedIn),
}

/// Arms the door and waits. A hangup here is not a failure: the program may dial in again.
async fn wait_for_program(
    host: &HostInner,
    core: &Core,
    extension: &ExtensionId,
    stop: &mut watch::Receiver<bool>,
    settings: &mut watch::Receiver<ExtensionSettings>,
    disabled: &mut watch::Receiver<BTreeSet<ExtensionId>>,
) -> Arrival {
    let (door_tx, door_rx) = oneshot::channel();
    host.abandon(extension);
    host.arm(extension, door_tx);
    core.set_status(
        extension,
        crate::ExtensionStatus::Waiting {
            reason: "waiting for its program to connect".to_owned(),
        },
    );
    let started_with = settings.borrow().of(extension);
    let linked = tokio::select! {
        biased;
        _ = stop.wait_for(|stop| *stop) => {
            host.abandon(extension);
            core.set_status(extension, crate::ExtensionStatus::Disabled);
            return Arrival::Stop;
        }
        Ok(_) = disabled.wait_for(|disabled| disabled.contains(extension)) => {
            host.abandon(extension);
            return Arrival::Again;
        }
        () = settings_changed(settings, extension, &started_with) => {
            host.abandon(extension);
            return Arrival::Again;
        }
        link = door_rx => link,
    };
    match linked {
        Ok(InboundLink { incoming, outgoing }) => Arrival::Ready(DialedIn {
            incoming,
            outgoing,
            started_with,
        }),
        Err(_) => {
            host.abandon(extension);
            Arrival::Again
        }
    }
}

/// What the pump needs from the core, apart from the pipes.
struct Live<'a> {
    core: &'a Core,
    extension: &'a ExtensionId,
    protocol: &'a ProtocolId,
    kinds: &'a [EntityKind],
    engine: &'a mut EngineLink,
    calls: &'a mut mpsc::Receiver<IncomingCall>,
    actions: &'a mut mpsc::Receiver<IncomingAction>,
}

fn exit_reason(status: std::io::Result<std::process::ExitStatus>) -> String {
    match status {
        Ok(status) if status.success() => "stopped unexpectedly".into(),
        Ok(status) => format!("exited {status}"),
        Err(error) => error.to_string(),
    }
}

/// Passes one chunk of a live stream on, without waiting. A chunk that's wrong ends the stream
/// with why; a stream nobody watches any more is told to stop.
fn live_chunk(
    live_feeds: &mut HashMap<u64, irori_protocol::LiveFeed>,
    stream: u64,
    chunk: Result<irori_protocol::LiveChunk, String>,
) -> Option<ToExt> {
    let feed = live_feeds.get_mut(&stream)?;
    let chunk = chunk.and_then(|chunk| chunk.check().map(|()| chunk));
    match chunk {
        Ok(chunk) => {
            if feed.forward(chunk).is_ok() {
                return None;
            }
            live_feeds.remove(&stream);
        }
        Err(why) => {
            if let Some(feed) = live_feeds.remove(&stream) {
                feed.end(Some(why));
            }
        }
    }
    Some(ToExt::LiveStop { stream })
}

/// How many talk messages wait for the pump: a second or so of sound for a couple of talks.
const TALK_OUT: usize = 128;

/// Passes a talk's sound to the extension as `talk_audio` until the page stops, then
/// `talk_stop`. Sound the pump can't take at once is dropped, never waited on; the stop always
/// gets through.
async fn pass_talk(stream: u64, mut audio: mpsc::Receiver<Vec<u8>>, out: mpsc::Sender<ToExt>) {
    while let Some(chunk) = audio.recv().await {
        let data = irori_protocol::talk::encode(&chunk);
        if let Err(mpsc::error::TrySendError::Closed(_)) =
            out.try_send(ToExt::TalkAudio { stream, data })
        {
            return;
        }
    }
    let _ = out.send(ToExt::TalkStop { stream }).await;
}

fn action_message(id: u64, incoming: &IncomingAction) -> ToExt {
    if incoming.removing() {
        return ToExt::Removing { id };
    }
    if let Some((from, method, params)) = incoming.asking() {
        return ToExt::AppRequest {
            id,
            method: method.to_owned(),
            params: params.clone(),
            caller: None,
            from: Some(from.to_owned()),
        };
    }
    if let Some(ask) = incoming.remembering() {
        return ToExt::PastHistory {
            id,
            unique_id: ask.unique_id.clone(),
            since: ask.since,
            until: ask.until,
            hourly: ask.hourly,
        };
    }
    if let Some(unique_id) = incoming.picturing() {
        return ToExt::CameraPicture {
            id,
            unique_id: unique_id.clone(),
        };
    }
    match incoming.unpairing() {
        Some((unique_id, force)) => ToExt::UnpairDevice {
            id,
            unique_id: unique_id.clone(),
            force,
        },
        None => ToExt::ActionCall {
            id,
            action_id: incoming.action_id.clone(),
            stop: incoming.stop,
            way: incoming.way.clone(),
            fields: incoming.fields.clone(),
        },
    }
}

/// Feeds one extension until it ends or Irori stops it.
///
/// `timing` is set for a process, which gets a grace period after being asked to stop and is
/// killed if it is still there. A program that dialed in has neither: the socket closing is the end.
async fn drive(
    live: &mut Live<'_>,
    stop: &mut watch::Receiver<bool>,
    settings: &mut watch::Receiver<ExtensionSettings>,
    disabled: &mut watch::Receiver<BTreeSet<ExtensionId>>,
    started_with: &serde_json::Value,
    link: &mut Link,
    timing: Option<Timing>,
) -> Outcome {
    let Live {
        core,
        extension,
        protocol,
        kinds,
        engine,
        calls,
        actions,
    } = live;
    let mut pending_calls: HashMap<u64, IncomingCall> = HashMap::new();
    let mut pending_actions: HashMap<u64, IncomingAction> = HashMap::new();
    // Live streams running in the extension, by the number this end gave each: where its video
    // goes. A feed whose far end has closed (nobody watches) is told to stop.
    let mut live_feeds: HashMap<u64, irori_protocol::LiveFeed> = HashMap::new();
    // Once a second, streams nobody watches any more are stopped. Its own pace: a sleep made
    // afresh each time round would never finish while the extension keeps talking.
    let mut sweep = tokio::time::interval(Duration::from_secs(1));
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Talks running in the extension, by the same numbers: where its words go. Their sound
    // comes through `talk_out`, from a task per talk, so the pump never waits on a page.
    let mut talk_lines: HashMap<u64, irori_protocol::TalkLine> = HashMap::new();
    let (talk_tx, mut talk_out) = mpsc::channel::<ToExt>(TALK_OUT);
    let mut next_call: u64 = 0;
    let mut next_action: u64 = 0;
    let child = &mut link.child;
    // A process that answers pings is pinged, and taken for hung once it has said nothing,
    // pongs included, for `quiet_for` (issue #98). One that never said it answers is left
    // alone: an extension built before pings, or written in another language without them.
    // A program that dialed in has the websocket's pings instead (`timing` is `None`).
    let mut answers_pings = false;
    let mut heard_at = Instant::now();
    let ping_every = timing.map_or(Timing::MAX, |timing| timing.ping_every);
    let quiet_for = timing.map_or(Timing::MAX, |timing| timing.quiet_for);
    let mut ping = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // After anything is written, the next turn is the extension's: what it has said is read
    // before anything more is written and before the ping weighs how long it has been quiet.
    // Without it, changes always waiting to go out to an engine would leave its pongs unread,
    // and it would be taken for hung while it was answering. Outside that turn writes come
    // first, as before, so an extension that talks without pause can't hold up commands either.
    let mut listen = false;

    let why = loop {
        tokio::select! {
            biased;
            () = async { let _ = stop.wait_for(|stop| *stop).await; } => break Outcome::Stopped,
            reason = async {
                match child.as_mut() {
                    Some(child) => exit_reason(child.wait().await),
                    None => std::future::pending().await,
                }
            } => {
                last_messages(
                    &mut link.incoming, core, extension, protocol, kinds, engine,
                    &mut pending_calls, &mut pending_actions, &mut live_feeds, &mut talk_lines,
                ).await;
                return Outcome::Ended(reason);
            }
            () = settings_changed(settings, extension, started_with) => {
                break Outcome::Reconfigured;
            }
            () = async {
                let _ = disabled.wait_for(|disabled| disabled.contains(extension)).await;
            } => break Outcome::Disabled,
            // Before the writes: timers, they can't hold them up, and below them a steady stream
            // of changes would keep them from ever running.
            //
            // Hung is nothing heard for `quiet_for`, to the moment. Not stale: the turn before
            // this one read whatever it had said.
            () = tokio::time::sleep_until(heard_at + quiet_for), if answers_pings && timing.is_some() && !listen => {
                return end_hung(&mut link.group, child, format!(
                    "the extension stopped answering: nothing from it for {} s",
                    quiet_for.as_secs()
                ));
            }
            _ = ping.tick(), if answers_pings && !listen => {
                let Some(timing) = timing else { continue };
                // One that has spoken lately has shown it's there; only a quiet one is asked.
                if heard_at.elapsed() < timing.ping_every {
                    continue;
                }
                listen = true;
                // Queued for the writer, so it waits only when the queue is full: a process
                // that stopped reading holds up its writer, not this loop.
                if let Err(outcome) = send(
                    &mut link.outgoing, &mut link.group, child, ToExt::Ping {}, write_deadline(Some(timing), answers_pings, heard_at),
                ).await {
                    return outcome;
                }
            }
            Some(incoming) = calls.recv(), if !listen => {
                listen = true;
                let id = next_call;
                next_call += 1;
                let call = incoming.call.clone();
                pending_calls.insert(id, incoming);
                if let Err(outcome) = send(
                    &mut link.outgoing, &mut link.group, child, ToExt::ServiceCall { id, call }, write_deadline(timing, answers_pings, heard_at),
                ).await {
                    return outcome;
                }
            }
            Some(incoming) = actions.recv(), if !listen => {
                listen = true;
                let id = next_action;
                next_action += 1;
                let message = if incoming.talking() {
                    let Some(talk) = incoming.into_talk() else { continue };
                    talk_lines.insert(id, talk.line);
                    tokio::spawn(pass_talk(id, talk.audio, talk_tx.clone()));
                    ToExt::TalkStart {
                        stream: id,
                        unique_id: talk.unique_id,
                    }
                } else if incoming.living().is_some() {
                    let Some(live) = incoming.into_live() else { continue };
                    let message = ToExt::LiveStart {
                        stream: id,
                        unique_id: live.unique_id,
                        quality: live.quality,
                        accepts: live.accepts,
                    };
                    live_feeds.insert(id, live.feed);
                    message
                } else {
                    let message = action_message(id, &incoming);
                    pending_actions.insert(id, incoming);
                    message
                };
                if let Err(outcome) = send(
                    &mut link.outgoing, &mut link.group, child, message, write_deadline(timing, answers_pings, heard_at),
                ).await {
                    return outcome;
                }
            }
            _ = sweep.tick(), if !listen && !live_feeds.is_empty() => {
                listen = true;
                let unwatched: Vec<u64> = live_feeds
                    .iter()
                    .filter(|(_, feed)| feed.is_closed())
                    .map(|(stream, _)| *stream)
                    .collect();
                for stream in unwatched {
                    live_feeds.remove(&stream);
                    if let Err(outcome) = send(
                        &mut link.outgoing, &mut link.group, child, ToExt::LiveStop { stream }, write_deadline(timing, answers_pings, heard_at),
                    ).await {
                        return outcome;
                    }
                }
            }
            Some(message) = talk_out.recv(), if !listen => {
                listen = true;
                if let ToExt::TalkStop { stream } = &message {
                    talk_lines.remove(stream);
                }
                if let Err(outcome) = send(
                    &mut link.outgoing, &mut link.group, child, message, write_deadline(timing, answers_pings, heard_at),
                ).await {
                    return outcome;
                }
            }
            message = engine.next_outgoing(core), if !listen => {
                listen = true;
                if let Some(message) = message
                    && let Err(outcome) = send(
                        &mut link.outgoing, &mut link.group, child, message, write_deadline(timing, answers_pings, heard_at),
                    ).await
                {
                    return outcome;
                }
            }
            msg = link.incoming.take() => {
                listen = false;
                match msg {
                    Ok(FromExt::Pong {}) => {
                        heard_at = Instant::now();
                        answers_pings = true;
                    }
                    Ok(from) => {
                        heard_at = Instant::now();
                        let from = match engine.handle(core, extension, from) {
                            Some(from) => from,
                            None => continue,
                        };
                        match apply_from_ext(
                            core, extension, protocol, kinds, from, &mut pending_calls,
                            &mut pending_actions, &mut live_feeds, &mut talk_lines,
                        ).await {
                            Ok(Some(reply)) => {
                                listen = true;
                                if let Err(outcome) = send(
                                    &mut link.outgoing, &mut link.group, child, reply, write_deadline(timing, answers_pings, heard_at),
                                ).await {
                                    return outcome;
                                }
                            }
                            Ok(None) => {}
                            Err(reason) => return Outcome::Ended(reason),
                        }
                    }
                    Err(reason) => return Outcome::Ended(exited_instead(child, reason).await),
                }
            }
            // The extension's turn, and it had nothing to say: writes may go again.
            () = std::future::ready(()), if listen => listen = false,
        }
    };

    let (Some(child), Some(timing)) = (child.as_mut(), timing) else {
        return why;
    };
    // Never waits: a hung process with a full pipe would otherwise hold up turning it off or
    // changing its settings for good. The grace period ends it either way.
    link.outgoing.stop().await;
    let grace = tokio::time::sleep(timing.stop_grace);
    tokio::pin!(grace);
    // Once the output fails it stays failed: asking again would answer at once, every time.
    let mut talking = true;
    loop {
        tokio::select! {
            biased;
            status = child.wait() => {
                let _ = status;
                last_messages(
                    &mut link.incoming, core, extension, protocol, kinds, engine,
                    &mut pending_calls, &mut pending_actions, &mut live_feeds, &mut talk_lines,
                ).await;
                return why;
            }
            () = &mut grace => {
                tracing::warn!(%extension, "extension did not stop in time; cancelling it");
                if let Some(group) = link.group.as_mut() {
                    group.kill();
                }
                let _ = child.start_kill();
                return why;
            }
            msg = link.incoming.take(), if talking => {
                let Ok(from) = msg else {
                    talking = false;
                    continue;
                };
                if let Some(from) = engine.handle(core, extension, from)
                    && let Ok(Some(reply)) = apply_from_ext(
                        core, extension, protocol, kinds, from, &mut pending_calls,
                        &mut pending_actions, &mut live_feeds, &mut talk_lines,
                    ).await
                {
                    link.outgoing.offer(reply);
                }
            }
        }
    }
}

/// How long an exited extension's last messages get to arrive.
const LAST_MESSAGES: Duration = Duration::from_secs(1);

/// Applies what an extension said just before it exited: a final report or its health would
/// otherwise be dropped with the reader. Its replies have no one to go to.
#[allow(clippy::too_many_arguments)]
async fn last_messages(
    incoming: &mut Incoming,
    core: &Core,
    extension: &ExtensionId,
    protocol: &ProtocolId,
    kinds: &[EntityKind],
    engine: &mut EngineLink,
    pending_calls: &mut HashMap<u64, IncomingCall>,
    pending_actions: &mut HashMap<u64, IncomingAction>,
    live_feeds: &mut HashMap<u64, irori_protocol::LiveFeed>,
    talk_lines: &mut HashMap<u64, irori_protocol::TalkLine>,
) {
    let until = Instant::now() + LAST_MESSAGES;
    while let Ok(Ok(from)) = tokio::time::timeout_at(until, incoming.take()).await {
        if let Some(from) = engine.handle(core, extension, from) {
            let _ = apply_from_ext(
                core,
                extension,
                protocol,
                kinds,
                from,
                pending_calls,
                pending_actions,
                live_feeds,
                talk_lines,
            )
            .await;
        }
    }
}

/// How long to wait, once an extension's output fails, for the process to say why it ended.
const EXIT_AFTER_OUTPUT: Duration = Duration::from_millis(200);

/// An extension's output usually ends because the process did: its exit says more than the
/// closed pipe. Any other failure, such as a line that didn't parse, is the reason as it is.
async fn exited_instead(child: &mut Option<Child>, reason: String) -> String {
    let Some(child) = child.as_mut().filter(|_| reason == OUTPUT_CLOSED) else {
        return reason;
    };
    match tokio::time::timeout(EXIT_AFTER_OUTPUT, child.wait()).await {
        Ok(status) => exit_reason(status),
        Err(_) => reason,
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_from_ext(
    core: &Core,
    extension: &ExtensionId,
    protocol: &ProtocolId,
    kinds: &[EntityKind],
    from: FromExt,
    pending_calls: &mut HashMap<u64, IncomingCall>,
    pending_actions: &mut HashMap<u64, IncomingAction>,
    live_feeds: &mut HashMap<u64, irori_protocol::LiveFeed>,
    talk_lines: &mut HashMap<u64, irori_protocol::TalkLine>,
) -> Result<Option<ToExt>, String> {
    let reply_id = match &from {
        FromExt::DescribeDevice { id, .. }
        | FromExt::DescribeEntity { id, .. }
        | FromExt::RemoveDevice { id, .. }
        | FromExt::RemoveEntity { id, .. }
        | FromExt::SetAvailability { id, .. }
        | FromExt::Load { id, .. }
        | FromExt::Store { id, .. } => Some(*id),
        _ => None,
    };
    match from {
        FromExt::DescribeDevice { device, .. } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(
                extension,
                protocol,
                kinds,
                Op::DescribeDevice(device, reply),
            );
            Ok(Some(reply_message(reply_id, rx).await))
        }
        FromExt::DescribeEntity { entity, .. } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(
                extension,
                protocol,
                kinds,
                Op::DescribeEntity(entity, reply),
            );
            Ok(Some(reply_message(reply_id, rx).await))
        }
        FromExt::RemoveDevice { unique_id, .. } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(
                extension,
                protocol,
                kinds,
                Op::RemoveDevice(unique_id, reply),
            );
            Ok(Some(reply_message(reply_id, rx).await))
        }
        FromExt::RemoveEntity { unique_id, .. } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(
                extension,
                protocol,
                kinds,
                Op::RemoveEntity(unique_id, reply),
            );
            Ok(Some(reply_message(reply_id, rx).await))
        }
        FromExt::SetAvailability {
            target,
            availability,
            ..
        } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(
                extension,
                protocol,
                kinds,
                Op::SetAvailability(target, availability, reply),
            );
            Ok(Some(reply_message(reply_id, rx).await))
        }
        FromExt::SetHealth { health } => {
            core.apply_op(extension, protocol, kinds, Op::SetHealth(health));
            Ok(None)
        }
        FromExt::SetWaiting { waiting } => {
            core.apply_op(extension, protocol, kinds, Op::SetWaiting(waiting));
            Ok(None)
        }
        FromExt::SetUnmodeled { unmodeled } => {
            core.apply_op(extension, protocol, kinds, Op::SetUnmodeled(unmodeled));
            Ok(None)
        }
        FromExt::SuggestLayout { floors, areas } => {
            let layout = irori_types::SuggestedLayout { floors, areas };
            core.apply_op(extension, protocol, kinds, Op::SuggestLayout(layout));
            Ok(None)
        }
        FromExt::SetNetworks { networks } => {
            core.apply_op(extension, protocol, kinds, Op::SetNetworks(networks));
            Ok(None)
        }
        FromExt::SetAvailableActions { actions } => {
            core.apply_op(extension, protocol, kinds, Op::SetAvailableActions(actions));
            Ok(None)
        }
        FromExt::SetActionOpen {
            action_id,
            closes_in_ms,
        } => {
            let remaining = closes_in_ms.map(std::time::Duration::from_millis);
            core.apply_op(
                extension,
                protocol,
                kinds,
                Op::SetActionOpen(action_id, remaining),
            );
            Ok(None)
        }
        FromExt::Load { key, .. } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(extension, protocol, kinds, Op::Load(key, reply));
            let result = rx.await.unwrap_or(Err(irori_protocol::Rejected(
                "the core is shutting down".into(),
            )));
            let (value, error) = match result {
                Ok(value) => (value, None),
                Err(rejected) => (None, Some(rejected.0)),
            };
            Ok(Some(ToExt::Loaded {
                id: reply_id.expect("load has id"),
                value,
                error,
            }))
        }
        FromExt::Store { key, value, .. } => {
            let (reply, rx) = oneshot::channel();
            core.apply_op(extension, protocol, kinds, Op::Store(key, value, reply));
            Ok(Some(reply_message(reply_id, rx).await))
        }
        FromExt::StateReport { report } => {
            core.apply_reports(extension, protocol, vec![report], 0);
            Ok(None)
        }
        FromExt::ServiceResult { id, error } => {
            if let Some(incoming) = pending_calls.remove(&id) {
                incoming.reply(match error {
                    None => Ok(()),
                    Some(error) => Err(error.into()),
                });
            }
            Ok(None)
        }
        FromExt::ActionResult { id, error } => {
            if let Some(incoming) = pending_actions.remove(&id) {
                incoming.reply(match error {
                    None => Ok(()),
                    Some(error) => Err(error),
                });
            }
            Ok(None)
        }
        FromExt::PictureResult { id, picture, error } => {
            if let Some(incoming) = pending_actions.remove(&id) {
                incoming.reply_picture(match (picture, error) {
                    (_, Some(error)) => Err(error),
                    (Some(picture), None) => irori_protocol::Picture::try_from(picture),
                    (None, None) => Err("it sent no picture".to_owned()),
                });
            }
            Ok(None)
        }
        FromExt::PastHistoryResult {
            id,
            changes,
            hours,
            error,
        } => {
            if let Some(incoming) = pending_actions.remove(&id) {
                incoming.reply_history(match error {
                    Some(error) => Err(error),
                    None => Ok(irori_protocol::Past { changes, hours }),
                });
            }
            Ok(None)
        }
        FromExt::LiveInit { stream, mime, data } => Ok(live_chunk(
            live_feeds,
            stream,
            irori_protocol::live::decode(&data).map(|data| irori_protocol::LiveChunk::Init {
                mime,
                data: data.into(),
            }),
        )),
        FromExt::LiveFragment { stream, key, data } => Ok(live_chunk(
            live_feeds,
            stream,
            irori_protocol::live::decode(&data).map(|data| irori_protocol::LiveChunk::Fragment {
                key,
                data: data.into(),
            }),
        )),
        FromExt::LiveEnd { stream, error } => {
            if let Some(feed) = live_feeds.remove(&stream) {
                feed.end(error);
            }
            Ok(None)
        }
        FromExt::TalkReady { stream } => {
            if let Some(line) = talk_lines.get(&stream) {
                line.ready();
            }
            Ok(None)
        }
        FromExt::TalkEnd { stream, error } => {
            if let Some(line) = talk_lines.remove(&stream) {
                line.end(error);
            }
            Ok(None)
        }
        // A protocol's answer to another extension's question; an engine's page's answers are
        // taken by `EngineLink::handle` before they get here.
        FromExt::AppAnswer { id, value, error } => {
            if let Some(incoming) = pending_actions.remove(&id) {
                incoming.reply_answer(match error {
                    None => Ok(value.unwrap_or(serde_json::Value::Null)),
                    Some(error) => Err(error),
                });
            }
            Ok(None)
        }
        // Answered by `EngineLink::handle` before they get here.
        FromExt::GetRegistry { .. }
        | FromExt::GetStates { .. }
        | FromExt::GetHistory { .. }
        | FromExt::GetReach { .. }
        | FromExt::Note { .. }
        | FromExt::Subscribe { .. }
        | FromExt::CallService { .. }
        | FromExt::AskExtension { .. } => Ok(None),
        // Counted by `drive` before it gets here; one that arrives late has nothing to answer.
        FromExt::Pong {} => Ok(None),
    }
}

/// The extension's icon, if its manifest names one and the file is an SVG.
fn read_icon(dir: &Path, manifest: &ExtensionManifest) -> Option<String> {
    manifest.extension.icon.as_ref().and_then(|path| {
        std::fs::read_to_string(dir.join(path.as_str()))
            .ok()
            .filter(|svg| svg.trim_start().starts_with("<svg"))
    })
}

async fn reply_message(
    id: Option<u64>,
    rx: oneshot::Receiver<Result<(), irori_protocol::Rejected>>,
) -> ToExt {
    let error = match rx.await {
        Ok(Ok(())) => None,
        Ok(Err(rejected)) => Some(rejected.0),
        Err(_) => Some("the core is shutting down".into()),
    };
    ToExt::Reply {
        id: id.expect("op has id"),
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line longer than any message is refused as too long, not read whole and then found
    /// not to be a message; what comes before it and the pipe's end read as they did.
    #[tokio::test]
    async fn a_line_longer_than_any_message_is_refused_without_being_held() {
        let mut said = br#"{"type":"remove_device","id":1,"unique_id":"lamp"}"#.to_vec();
        said.push(b'\n');
        said.extend(vec![b'x'; MAX_LINE + 10]);
        let mut stdout = BufReader::new(said.as_slice());
        assert!(matches!(
            read_message(&mut stdout).await,
            Ok(FromExt::RemoveDevice { .. })
        ));
        let error = read_message(&mut stdout).await.expect_err("too long");
        assert!(error.contains("longer than"), "{error}");

        let mut ended = BufReader::new(&b""[..]);
        assert_eq!(
            read_message(&mut ended).await.expect_err("closed"),
            OUTPUT_CLOSED
        );
    }

    /// A message of exactly `MAX_LINE` bytes, its newline not counted, is read; one byte more
    /// is refused as too long.
    #[tokio::test]
    async fn a_message_of_exactly_max_line_is_read_and_one_byte_more_is_not() {
        fn line_of(len: usize) -> Vec<u8> {
            let (start, end) = (r#"{"type":"app_answer","id":1,"error":""#, r#""}"#);
            let mut line = start.as_bytes().to_vec();
            line.resize(len - end.len(), b'x');
            line.extend_from_slice(end.as_bytes());
            line.push(b'\n');
            line
        }
        let at_limit = line_of(MAX_LINE);
        let mut stdout = BufReader::new(at_limit.as_slice());
        let read = read_message(&mut stdout).await;
        assert!(
            matches!(read, Ok(FromExt::AppAnswer { .. })),
            "{:.200}",
            format!("{read:?}")
        );

        let over = line_of(MAX_LINE + 1);
        let mut stdout = BufReader::new(over.as_slice());
        let error = read_message(&mut stdout).await.expect_err("too long");
        assert!(error.contains("longer than"), "{error}");
    }

    /// A line cut at the bound in the middle of a character is too long, not bad UTF-8.
    #[tokio::test]
    async fn a_line_cut_inside_a_character_is_too_long() {
        let mut line = br#"{"type":"app_answer","id":1,"error":""#.to_vec();
        line.resize(MAX_LINE, b'x');
        // `é` is two bytes; the bound falls between them.
        line.extend_from_slice("é\"}\n".as_bytes());
        let mut stdout = BufReader::new(line.as_slice());
        let error = read_message(&mut stdout).await.expect_err("too long");
        assert!(error.contains("longer than"), "{error}");
    }

    /// A line that fits but isn't UTF-8 is refused as an invalid message.
    #[tokio::test]
    async fn a_line_that_fits_but_isnt_utf8_is_an_invalid_message() {
        let mut stdout =
            BufReader::new(&b"{\"type\":\"app_answer\",\"id\":1,\"error\":\"\xff\"}\n"[..]);
        let error = read_message(&mut stdout).await.expect_err("not UTF-8");
        assert!(error.starts_with("invalid message"), "{error}");
    }

    /// A protocol for `drive` to run against a pretend extension.
    const PRETEND: &str = r#"
        [extension]
        id = "pretend"
        name = "Pretend"
        version = "0.1.0"
        irori = ">=0.0.0"

        [[contributes.protocol]]
        iot_class = "local_push"
        entity_kinds = ["switch"]
        run = { command = "bin/pretend" }
    "#;

    /// Runs `drive` against a pretend extension: `pretend` gets what `drive` sends (`queue`
    /// waiting at most, the first already taken by a ping when `full`), a sender for what the
    /// extension says, and the stop switch. Gives back how `drive` ended and how long it ran.
    async fn drive_against<Pretend>(
        timing: Timing,
        queue: usize,
        full: bool,
        child: Option<Child>,
        pretend: impl FnOnce(
            mpsc::Receiver<ToExt>,
            mpsc::Sender<FromExt>,
            watch::Sender<bool>,
        ) -> Pretend,
    ) -> (Outcome, Duration)
    where
        Pretend: std::future::Future<Output = ()>,
    {
        let core = Core::new(Arc::new(crate::SystemClock));
        let manifest = irori_protocol::parse_manifest(PRETEND).expect("a manifest");
        let mut engine = EngineLink::new(&manifest);
        let extension = ExtensionId::try_from("pretend").expect("an id");
        let protocol = ProtocolId::try_from("pretend").expect("an id");
        let (_calls_tx, mut calls) = mpsc::channel(1);
        let (_actions_tx, mut actions) = mpsc::channel(1);
        let (stop_tx, mut stop) = watch::channel(false);
        let (_settings_tx, mut settings) = watch::channel(ExtensionSettings::default());
        let (_disabled_tx, mut disabled) = watch::channel(BTreeSet::new());
        let started_with = ExtensionSettings::default().of(&extension);
        let (to_ext_tx, to_ext) = mpsc::channel(queue);
        if full {
            to_ext_tx.try_send(ToExt::Ping {}).expect("room");
        }
        let (from_ext_tx, from_ext) = mpsc::channel(8);
        let mut link = Link {
            outgoing: Outgoing::Process(to_ext_tx),
            incoming: Incoming::Inbound(from_ext),
            child,
            group: None,
            reading: None,
        };
        let mut live = Live {
            core: &core,
            extension: &extension,
            protocol: &protocol,
            kinds: &[],
            engine: &mut engine,
            calls: &mut calls,
            actions: &mut actions,
        };
        let started = Instant::now();
        let driving = async {
            let outcome = drive(
                &mut live,
                &mut stop,
                &mut settings,
                &mut disabled,
                &started_with,
                &mut link,
                Some(timing),
            )
            .await;
            (outcome, started.elapsed())
        };
        tokio::select! {
            ended = driving => ended,
            () = pretend(to_ext, from_ext_tx, stop_tx) => panic!("the pretend extension ended first"),
        }
    }

    fn ended(outcome: &Outcome) -> &str {
        match outcome {
            Outcome::Ended(reason) => reason,
            other => panic!("not ended: {other:?}"),
        }
    }

    /// A process that keeps talking is never pinged; once it goes quiet, the ping goes after
    /// `ping_every` of quiet, and before two.
    #[tokio::test(start_paused = true)]
    async fn a_ping_goes_only_after_ping_every_of_quiet() {
        let timing = Timing::default();
        let (outcome, _) = drive_against(
            timing,
            WRITES_WAITING,
            false,
            None,
            |mut to_ext, from_ext, stop| async move {
                from_ext.send(FromExt::Pong {}).await.expect("heard");
                for _ in 0..5 {
                    tokio::time::sleep(timing.ping_every * 2 / 3).await;
                    from_ext.send(FromExt::Pong {}).await.expect("heard");
                    assert!(to_ext.try_recv().is_err(), "pinged while it was talking");
                }
                let last = Instant::now();
                let ping = to_ext.recv().await.expect("a ping");
                assert!(matches!(ping, ToExt::Ping {}), "{ping:?}");
                let quiet = last.elapsed();
                assert!(
                    quiet >= timing.ping_every && quiet <= timing.ping_every * 2,
                    "pinged after {quiet:?} of quiet"
                );
                stop.send(true).expect("stopped");
                std::future::pending::<()>().await;
            },
        )
        .await;
        assert!(matches!(outcome, Outcome::Stopped), "{outcome:?}");
    }

    /// A process that answers pings and then says nothing more, while it still takes what it's
    /// sent, is taken for hung `quiet_for` after it last spoke: not at the next ping's tick.
    #[tokio::test(start_paused = true)]
    async fn a_quiet_process_is_hung_exactly_quiet_for_after_it_last_spoke() {
        let timing = Timing::default();
        let spoke = Duration::from_secs(5);
        let (outcome, ran) = tokio::time::timeout(
            timing.quiet_for * 3,
            drive_against(
                timing,
                WRITES_WAITING,
                false,
                None,
                |mut to_ext, from_ext, stop| async move {
                    let _stop = stop;
                    tokio::time::sleep(spoke).await;
                    from_ext.send(FromExt::Pong {}).await.expect("heard");
                    while to_ext.recv().await.is_some() {}
                    std::future::pending::<()>().await;
                },
            ),
        )
        .await
        .expect("taken for hung, not left running");
        assert!(ended(&outcome).contains("stopped answering"), "{outcome:?}");
        let quiet = ran - spoke;
        assert!(
            quiet >= timing.quiet_for && quiet <= timing.quiet_for + Duration::from_millis(1),
            "taken for hung after {quiet:?} of quiet"
        );
    }

    /// A process that has stopped reading as well: once its queue is full, a write waits for
    /// room, and the process is taken for hung at most `ping_every` after its quiet window.
    #[tokio::test(start_paused = true)]
    async fn a_process_that_stops_reading_is_hung_at_most_ping_every_after_its_window() {
        let timing = Timing::default();
        let spoke = Duration::from_secs(5);
        let (outcome, ran) = tokio::time::timeout(
            timing.quiet_for * 3,
            drive_against(
                timing,
                1,
                false,
                None,
                |to_ext, from_ext, stop| async move {
                    let _stop = stop;
                    let _to_ext = to_ext;
                    tokio::time::sleep(spoke).await;
                    from_ext.send(FromExt::Pong {}).await.expect("heard");
                    std::future::pending::<()>().await;
                },
            ),
        )
        .await
        .expect("taken for hung, not left running");
        let quiet = ran - spoke;
        assert!(
            quiet >= timing.quiet_for && quiet <= timing.quiet_for + timing.ping_every,
            "taken for hung after {quiet:?} of quiet: {outcome:?}"
        );
        ended(&outcome);
    }

    /// Turning off a process whose queue is full doesn't wait to say `stop`: it gets its grace
    /// period and is ended (issue #172).
    #[tokio::test]
    async fn a_process_that_isnt_reading_is_stopped_within_its_grace() {
        let timing = Timing {
            ping_every: Duration::from_secs(5),
            quiet_for: Duration::from_secs(30),
            stop_grace: Duration::from_millis(200),
            ..Timing::default()
        };
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("a child");
        let stopping = drive_against(
            timing,
            1,
            true,
            Some(child),
            |to_ext, from_ext, stop| async move {
                let _to_ext = to_ext;
                from_ext.send(FromExt::Pong {}).await.expect("heard");
                stop.send(true).expect("stopped");
                std::future::pending::<()>().await;
            },
        );
        let (outcome, ran) = tokio::time::timeout(Duration::from_secs(5), stopping)
            .await
            .expect("stopped in time, not held up saying stop");
        assert!(matches!(outcome, Outcome::Stopped), "{outcome:?}");
        assert!(ran < Duration::from_secs(2), "{ran:?}");
    }

    /// However long a process that answers pings has been quiet, a write to it gets at least
    /// `ping_every` before it's taken for hung: being quiet is the ping's to judge, and a write
    /// with no time at all would end a process that is reading, the moment its pipe was briefly
    /// full ("a message to it waited 0 s").
    #[tokio::test(start_paused = true)]
    async fn a_write_waits_at_least_ping_every_however_quiet_the_process() {
        let timing = Timing::default();
        let heard_at = Instant::now();
        assert_eq!(
            write_deadline(Some(timing), true, heard_at),
            Some(timing.quiet_for),
            "just heard: the whole quiet window"
        );
        tokio::time::advance(timing.quiet_for - timing.ping_every / 2).await;
        assert_eq!(
            write_deadline(Some(timing), true, heard_at),
            Some(timing.ping_every),
            "what is left of the window, but not less than ping_every"
        );
        tokio::time::advance(timing.quiet_for * 10).await;
        assert_eq!(
            write_deadline(Some(timing), true, heard_at),
            Some(timing.ping_every),
            "the window long spent: still ping_every, never zero"
        );
        assert_eq!(write_deadline(Some(timing), false, heard_at), None);
        assert_eq!(write_deadline(None, true, heard_at), None);
    }

    #[test]
    fn an_extension_line_keeps_its_own_level_and_loses_its_own_timestamp() {
        assert_eq!(
            said_at("2026-09-28T13:38:35.043301Z  WARN connected without authentication"),
            (
                Some(tracing::Level::WARN),
                "connected without authentication"
            )
        );
        assert_eq!(
            said_at("ERROR could not open /dev/ttyUSB0"),
            (Some(tracing::Level::ERROR), "could not open /dev/ttyUSB0")
        );
        // Anything else is all message, with no level to go by.
        assert_eq!(said_at("ser: opening port"), (None, "ser: opening port"));
        assert_eq!(said_at("ready"), (None, "ready"));
        assert_eq!(
            said_at("Warning: it is odd"),
            (None, "Warning: it is odd"),
            "a word in a sentence is not a level"
        );
    }

    /// `BufRead::lines` stops at the first byte sequence that isn't UTF-8. An extension's
    /// stderr is arbitrary bytes; one bad line must not end the read, or the lines after it
    /// — often the actual reason it died — are never kept, and a chatty child can block once
    /// the pipe fills.
    #[tokio::test]
    async fn stderr_is_still_read_after_a_line_that_isnt_utf8() {
        use tokio::io::AsyncWriteExt as _;

        let core = Core::new(Arc::new(crate::SystemClock));
        let extension = ExtensionId::try_from("loud").expect("valid");
        let (mut writer, reader) = tokio::io::duplex(64);
        let reading = tokio::spawn(keep_what_it_says(core.clone(), extension.clone(), reader));

        writer
            .write_all(b"bad \xff byte\nstill here after the bad line\n")
            .await
            .expect("the pipe takes both lines");
        drop(writer);
        reading
            .await
            .expect("the reader finishes at EOF, not at the bad byte");

        let log = core.log(&extension);
        assert!(
            log.iter()
                .any(|line| line.contains("still here after the bad line")),
            "{log:?}"
        );
        assert!(
            log.iter().any(|line| line.contains('\u{FFFD}')),
            "the bad byte is kept, lossy, rather than ending the read: {log:?}"
        );
    }

    #[test]
    fn a_config_schema_is_read_and_parsed() {
        let dir = tempfile::tempdir().expect("a temp dir");
        std::fs::write(
            dir.path().join("config.schema.json"),
            r#"{"type": "object"}"#,
        )
        .expect("writes");
        let path = PackagePath::try_from("config.schema.json").expect("valid");

        let schema = load_config_schema(dir.path(), &path).expect("reads and parses");
        assert_eq!(schema, serde_json::json!({"type": "object"}));
    }

    #[test]
    fn a_missing_config_schema_names_the_path_it_looked_for() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = PackagePath::try_from("config.schema.json").expect("valid");

        let error = load_config_schema(dir.path(), &path).expect_err("nothing there");
        assert!(
            error.contains("config.schema.json"),
            "should name the path it looked for: {error}"
        );
    }

    #[test]
    fn a_malformed_config_schema_names_the_path_not_just_a_parse_error() {
        let dir = tempfile::tempdir().expect("a temp dir");
        std::fs::write(dir.path().join("config.schema.json"), "not json at all").expect("writes");
        let path = PackagePath::try_from("config.schema.json").expect("valid");

        let error = load_config_schema(dir.path(), &path).expect_err("malformed json");
        assert!(
            error.contains("config.schema.json"),
            "should name the path, not just the parse error: {error}"
        );
    }
}
