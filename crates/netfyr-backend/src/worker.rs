use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use netfyr_state::Match;
use netfyr_state::plan::{InterfaceId, NamespaceId, Observation, StateDiff};
use tokio::sync::{mpsc, oneshot};

use crate::executor::{
    apply_partial_plan, apply_plan, failed_report, preview_partial_plan, preview_plan,
    preview_report,
};
use crate::linux::LinuxTransport;
use crate::{
    ApplyReport, BackendError, BackendErrorKind, BackendFuture, DryRunReport, ETHERNET,
    NetworkBackend,
};

enum Request {
    Query(Match, oneshot::Sender<Result<Observation, BackendError>>),
    Apply(Option<InterfaceId>, StateDiff, oneshot::Sender<ApplyReport>),
    Preview(
        Option<InterfaceId>,
        StateDiff,
        oneshot::Sender<DryRunReport>,
    ),
}

/// A handle to a worker whose sockets and ioctls belong to one retained netns.
#[derive(Clone)]
pub struct NetlinkBackend {
    namespace: NamespaceId,
    sender: mpsc::Sender<Request>,
}

fn disconnected() -> BackendError {
    BackendError::new(
        BackendErrorKind::Internal,
        "namespace worker stopped before accepting the request",
    )
}

fn context(error: BackendError, what: &str) -> BackendError {
    BackendError {
        message: format!("{what}: {}", error.message),
        ..error
    }
}

pub(crate) fn open_namespace(path: &Path) -> Result<File, BackendError> {
    let describe = |error| {
        context(
            BackendError::from_io(BackendErrorKind::NotFound, error),
            &format!("open namespace {}", path.display()),
        )
    };
    // O_NONBLOCK keeps a FIFO from blocking; O_NOCTTY keeps a terminal from
    // becoming the controlling one.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(describe)?;
    // SAFETY: statfs is plain data; fstatfs fills it for the live descriptor.
    let mut filesystem: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut filesystem) } != 0 {
        return Err(describe(io::Error::last_os_error()));
    }
    // The width of f_type and NSFS_MAGIC differs between libc targets.
    #[allow(clippy::unnecessary_cast)]
    let nsfs = filesystem.f_type as i64 == libc::NSFS_MAGIC as i64;
    if !nsfs {
        return Err(BackendError::new(
            BackendErrorKind::UnsupportedOperation,
            format!("{} is not a namespace file", path.display()),
        ));
    }
    Ok(file)
}

// Driver and PCI path are known only after enrichment, so ignore them here.
fn may_match(selector: &Match, spec: &Match) -> bool {
    Match {
        driver: None,
        pci_path: None,
        ..selector.clone()
    }
    .matches(spec)
}

fn filter_query(
    selector: &Match,
    mut observation: Observation,
) -> Result<Observation, BackendError> {
    if let Some(name) = &selector.name {
        if !observation
            .devices
            .iter()
            .any(|device| device.identity.name == *name)
        {
            return Err(BackendError::new(
                BackendErrorKind::NotFound,
                format!("no interface named {name}"),
            ));
        }
    }
    observation
        .devices
        .retain(|device| selector.matches(&device.state.match_spec));
    Ok(observation)
}

impl NetlinkBackend {
    /// Open a network namespace (for example `/run/netns/test`). This never
    /// changes the calling thread's namespace. Opening the current namespace
    /// does not require the privilege needed to enter a different namespace.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, BackendError> {
        Self::open_worker(path.as_ref(), false)
    }

    /// Open a worker with the optional kernel topology observer for partial MTU
    /// changes. It checks for upper and lower links, including links outside
    /// the namespace that a link dump can miss. Partial MTU changes reject
    /// effects the backend cannot determine, including those on dependent
    /// links and those of driver-specific MTU setters.
    ///
    /// The observer needs kernel BTF, fentry, and permission to load and attach
    /// tracing BPF from the initial PID namespace. Its attachment ends with the
    /// worker.
    pub fn open_with_mtu_topology(path: impl AsRef<Path>) -> Result<Self, BackendError> {
        Self::open_worker(path.as_ref(), true)
    }

    fn open_worker(path: &Path, observe_mtu_topology: bool) -> Result<Self, BackendError> {
        let namespace_file = open_namespace(path)?;
        let metadata = namespace_file.metadata().map_err(|error| {
            context(
                BackendError::from_io(BackendErrorKind::Internal, error),
                "namespace metadata",
            )
        })?;
        let namespace = NamespaceId {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let (sender, mut receiver) = mpsc::channel(16);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("netfyr-netns".into())
            .spawn(move || {
                let setup = (|| {
                    let current =
                        std::fs::metadata("/proc/thread-self/ns/net").map_err(|error| {
                            BackendError::from_io(BackendErrorKind::Internal, error)
                        })?;
                    if current.dev() != namespace.device || current.ino() != namespace.inode {
                        // The FD is held for the entire worker lifetime. Only this
                        // dedicated thread enters it, before any socket is opened.
                        // SAFETY: setns takes a live descriptor and a namespace type.
                        if unsafe { libc::setns(namespace_file.as_raw_fd(), libc::CLONE_NEWNET) }
                            != 0
                        {
                            // EINVAL: an nsfs file for another namespace type.
                            return Err(context(
                                BackendError::from_io(
                                    BackendErrorKind::UnsupportedOperation,
                                    io::Error::last_os_error(),
                                ),
                                "enter namespace",
                            ));
                        }
                    }
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|err| {
                            BackendError::new(BackendErrorKind::Internal, err.to_string())
                        })
                })();
                let runtime = match setup {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let mut transport = match LinuxTransport::new(namespace).await {
                        Ok(transport) => transport,
                        Err(error) => {
                            let _ = ready_tx.send(Err(error));
                            return;
                        }
                    };
                    if observe_mtu_topology {
                        if let Err(error) = transport.enable_mtu_topology() {
                            let _ = ready_tx.send(Err(error));
                            return;
                        }
                    }
                    if ready_tx.send(Ok(())).is_err() {
                        return;
                    }
                    loop {
                        let request = tokio::select! {
                            request = receiver.recv() => request,
                            () = transport.next_notification() => continue,
                        };
                        let Some(request) = request else {
                            break;
                        };
                        match request {
                            Request::Query(selector, response) => {
                                let result = transport
                                    .inventory(|spec| may_match(&selector, spec))
                                    .await
                                    .and_then(|observation| filter_query(&selector, observation));
                                let _ = response.send(result);
                            }
                            Request::Apply(target, diff, response) => {
                                let cancelled = || response.is_closed();
                                let report = match target {
                                    Some(target) => {
                                        apply_partial_plan(
                                            &mut transport,
                                            &target,
                                            &diff,
                                            &cancelled,
                                        )
                                        .await
                                    }
                                    None => apply_plan(&mut transport, &diff, &cancelled).await,
                                };
                                let _ = response.send(report);
                            }
                            Request::Preview(target, diff, response) => {
                                let report = match target {
                                    Some(target) => {
                                        preview_partial_plan(&mut transport, &target, &diff).await
                                    }
                                    None => preview_plan(&mut transport, &diff).await,
                                };
                                let _ = response.send(report);
                            }
                        }
                    }
                    drop(namespace_file);
                });
            })
            .map_err(|err| {
                BackendError::new(
                    BackendErrorKind::Internal,
                    format!("start namespace worker: {err}"),
                )
            })?;
        ready_rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| disconnected())??;
        Ok(Self { namespace, sender })
    }

    /// Open the calling thread's network namespace.
    pub fn current() -> Result<Self, BackendError> {
        Self::open("/proc/thread-self/ns/net")
    }

    /// Open the calling thread's namespace with the MTU topology observer.
    pub fn current_with_mtu_topology() -> Result<Self, BackendError> {
        Self::open_with_mtu_topology("/proc/thread-self/ns/net")
    }

    async fn apply_diff(&self, target: Option<&InterfaceId>, diff: &StateDiff) -> ApplyReport {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(Request::Apply(target.cloned(), diff.clone(), tx))
            .await
            .is_err()
        {
            return failed_report(diff, disconnected());
        }
        rx.await.unwrap_or_else(|_| ApplyReport {
            diagnostics: diff.diagnostics.clone(),
            request_error: Some(BackendError::new(
                BackendErrorKind::OutcomeUnknown,
                "namespace worker stopped before reporting apply outcomes",
            )),
            ..ApplyReport::default()
        })
    }

    async fn preview_diff(&self, target: Option<&InterfaceId>, diff: &StateDiff) -> DryRunReport {
        let (tx, rx) = oneshot::channel();
        if self
            .sender
            .send(Request::Preview(target.cloned(), diff.clone(), tx))
            .await
            .is_err()
        {
            return preview_report(diff, failed_report(diff, disconnected()));
        }
        rx.await.unwrap_or_else(|_| {
            let error = BackendError::new(
                BackendErrorKind::Internal,
                "namespace worker stopped before reporting dry-run validation",
            );
            preview_report(diff, failed_report(diff, error))
        })
    }
}

impl NetworkBackend for NetlinkBackend {
    fn namespace(&self) -> NamespaceId {
        self.namespace
    }

    fn supported_entities(&self) -> &'static [&'static str] {
        &[ETHERNET]
    }

    fn query<'a>(
        &'a self,
        selector: &'a Match,
    ) -> BackendFuture<'a, Result<Observation, BackendError>> {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            self.sender
                .send(Request::Query(selector.clone(), tx))
                .await
                .map_err(|_| disconnected())?;
            rx.await.map_err(|_| disconnected())?
        })
    }

    fn apply<'a>(&'a self, diff: &'a StateDiff) -> BackendFuture<'a, ApplyReport> {
        Box::pin(self.apply_diff(None, diff))
    }

    fn dry_run<'a>(&'a self, diff: &'a StateDiff) -> BackendFuture<'a, DryRunReport> {
        Box::pin(self.preview_diff(None, diff))
    }

    fn apply_partial<'a>(
        &'a self,
        target: &'a InterfaceId,
        diff: &'a StateDiff,
    ) -> BackendFuture<'a, ApplyReport> {
        Box::pin(self.apply_diff(Some(target), diff))
    }

    fn dry_run_partial<'a>(
        &'a self,
        target: &'a InterfaceId,
        diff: &'a StateDiff,
    ) -> BackendFuture<'a, DryRunReport> {
        Box::pin(self.preview_diff(Some(target), diff))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use netfyr_state::plan::{DeviceObservation, InterfaceId, Operation, OperationKind};
    use netfyr_state::{Source, State};

    use super::*;

    #[tokio::test]
    async fn disconnected_worker_rejects_empty_apply_and_preview() {
        let (sender, receiver) = mpsc::channel(1);
        let backend = NetlinkBackend {
            namespace: NamespaceId {
                device: 4,
                inode: 1,
            },
            sender,
        };
        drop(receiver);
        let diff = StateDiff::default();
        let apply = backend.apply(&diff).await;
        let preview = backend.dry_run(&diff).await;
        assert_eq!((apply.is_success(), preview.is_success()), (false, false));
        assert_eq!(apply.request_error, Some(disconnected()));
        assert_eq!(preview.request_error, apply.request_error);
    }

    #[tokio::test]
    async fn lost_apply_reply_reports_no_unconfirmed_operation_outcomes() {
        let (sender, mut receiver) = mpsc::channel(1);
        let namespace = NamespaceId {
            device: 4,
            inode: 1,
        };
        let backend = NetlinkBackend { namespace, sender };
        let target = InterfaceId {
            namespace,
            index: 7,
            generation: 1,
            name: "eth0".into(),
            device_type: ETHERNET.into(),
            mac: None,
        };
        let diff = StateDiff {
            operations: vec![
                Operation {
                    target: target.clone(),
                    kind: OperationKind::SetMtu(1600),
                    depends_on: Vec::new(),
                    address_group: None,
                },
                Operation {
                    target,
                    kind: OperationKind::SetEnabled(true),
                    depends_on: vec![0],
                    address_group: None,
                },
            ],
            ..StateDiff::default()
        };
        let worker = async {
            let Request::Apply(None, plan, response) = receiver.recv().await.unwrap() else {
                panic!("expected apply request");
            };
            assert_eq!(plan, diff);
            drop(response);
        };
        let (report, ()) = futures_util::future::join(backend.apply(&diff), worker).await;
        assert_eq!(
            (
                report.succeeded.len(),
                report.failed.len(),
                report.skipped.len()
            ),
            (0, 0, 0),
        );
        assert!(!report.is_success());
        assert_eq!(
            report.request_error.unwrap().kind,
            BackendErrorKind::OutcomeUnknown,
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("netfyr-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn only_namespace_files_are_accepted() {
        let missing = NetlinkBackend::open("/nonexistent/netfyr/ns")
            .err()
            .unwrap();
        assert_eq!(missing.kind, BackendErrorKind::NotFound);
        assert_eq!(missing.errno, Some(libc::ENOENT));

        let regular = scratch("regular");
        std::fs::write(&regular, b"").unwrap();
        let error = NetlinkBackend::open(&regular).err().unwrap();
        std::fs::remove_file(&regular).unwrap();
        assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);

        let fifo = scratch("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let error = NetlinkBackend::open(&fifo).err().unwrap();
        std::fs::remove_file(&fifo).unwrap();
        assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
    }

    #[test]
    fn enrichment_ignores_criteria_known_only_after_enrichment() {
        let spec = Match {
            name: Some("eth0".into()),
            r#type: Some(ETHERNET.into()),
            ..Match::default()
        };
        let by_driver = Match {
            name: Some("eth0".into()),
            driver: Some("veth".into()),
            pci_path: Some("0000:00:1f.6".into()),
            ..Match::default()
        };
        assert!(may_match(&by_driver, &spec));
        let other = Match {
            name: Some("eth1".into()),
            ..by_driver
        };
        assert!(!may_match(&other, &spec));
        assert!(may_match(&Match::default(), &spec));
    }

    #[test]
    fn only_an_absent_named_interface_is_not_found() {
        let identity = InterfaceId {
            namespace: NamespaceId {
                device: 4,
                inode: 1,
            },
            index: 7,
            generation: 1,
            name: "eth0".into(),
            device_type: ETHERNET.into(),
            mac: Some("02:00:00:00:00:01".into()),
        };
        let mut state = State::new(Source::Kernel);
        state.match_spec = Match {
            name: Some(identity.name.clone()),
            r#type: Some(ETHERNET.into()),
            mac: identity.mac.clone(),
            ..Match::default()
        };
        let observation = Observation {
            devices: vec![DeviceObservation {
                identity,
                state,
                addresses: Vec::new(),
                addresses_complete: true,
                observed_at: Instant::now(),
            }],
            diagnostics: Vec::new(),
        };
        let query = |selector: Match| filter_query(&selector, observation.clone());
        let named = |name: &str| Match {
            name: Some(name.into()),
            ..Match::default()
        };
        assert_eq!(query(named("eth0")).unwrap().devices.len(), 1);
        let other_mac = Match {
            mac: Some("02:00:00:00:00:02".into()),
            ..named("eth0")
        };
        assert!(query(other_mac).unwrap().devices.is_empty());
        let error = query(named("eth1")).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::NotFound);
    }
}
