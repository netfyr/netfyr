use netfyr_state::plan::InterfaceId;

use super::{LinuxTransport, ParsedLink};
use crate::{BackendError, BackendErrorKind};

impl LinuxTransport {
    pub(crate) fn enable_mtu_topology(&mut self) -> Result<(), BackendError> {
        #[cfg(feature = "mtu-topology-bpf")]
        {
            self.mtu_topology = Some(AdjacencyObserver::open()?);
            Ok(())
        }
        #[cfg(not(feature = "mtu-topology-bpf"))]
        Err(BackendError::new(
            BackendErrorKind::UnsupportedOperation,
            "This build lacks the mtu-topology-bpf feature",
        ))
    }

    pub(super) async fn prove_mtu_topology(
        &mut self,
        target: &InterfaceId,
        expected_mtu: u32,
    ) -> Result<ParsedLink, BackendError> {
        #[cfg(feature = "mtu-topology-bpf")]
        {
            let observer = self
                .mtu_topology
                .as_ref()
                .ok_or_else(|| unavailable(target))?;
            let trigger = observer.arm(target)?;
            // Exact RTM_GETLINK takes RTNL and calls linkwatch_sync_dev on the
            // sending thread. Keep this scoped to the namespace worker.
            let observed = self.observe_target_link(target).await;
            let observer = self.mtu_topology.as_ref().expect("observer remains open");
            let sampled = observer.disarm(trigger, target, expected_mtu);
            let link = observed?;
            sampled?;
            Ok(link)
        }
        #[cfg(not(feature = "mtu-topology-bpf"))]
        {
            let _ = expected_mtu;
            Err(unavailable(target))
        }
    }
}

fn unavailable(target: &InterfaceId) -> BackendError {
    BackendError::new(
        BackendErrorKind::UnsupportedOperation,
        format!(
            "Cannot rule out dependent links in other network namespaces for {} without the MTU topology observer",
            target.name,
        ),
    )
}

#[cfg(feature = "mtu-topology-bpf")]
pub(super) use bpf::AdjacencyObserver;

#[cfg(feature = "mtu-topology-bpf")]
mod bpf {
    use std::ffi::CStr;
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    use libbpf_rs::{Link, MapCore, MapFlags, MapHandle, ObjectBuilder};
    use netfyr_state::plan::InterfaceId;

    use crate::{BackendError, BackendErrorKind};

    const KEY: [u8; 4] = [0; 4];
    const VALUE_LEN: usize = 24;
    const HAS_ADJACENT_LINK: u32 = 3;
    const HAS_DRIVER_MTU_SETTER: u32 = 4;
    const HAS_TIPC_BEARER: u32 = 8;
    const HAS_DEVICE_PROTOCOL_HANDLERS: u32 = 16;
    const HAS_KERNEL_RDMA_MTU_CONSUMERS: u32 = 32;
    // Linux UAPI init_ns_ino at include/uapi/linux/nsfs.h.
    const PID_NS_INIT_INO: u64 = 0xefff_fffc;
    // Linux UAPI from include/uapi/linux/fs.h and linux/openat2.h.
    const PROCFS_ROOT_INO: u64 = 1;
    const RESOLVE_NO_XDEV: u64 = 0x01;
    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_NO_SYMLINKS: u64 = 0x04;

    pub(crate) struct AdjacencyObserver {
        _link: Link,
        map: MapHandle,
    }

    impl AdjacencyObserver {
        pub(super) fn open() -> Result<Self, BackendError> {
            // The BPF helper returns initial-namespace TIDs, while gettid
            // returns caller-namespace TIDs. Their values must be comparable.
            let pid_ns = crate::worker::open_namespace(Path::new("/proc/thread-self/ns/pid"))
                .map_err(probe_unavailable)?;
            if pid_ns.metadata().map_err(probe_unavailable)?.ino() != PID_NS_INIT_INO {
                return Err(probe_unavailable(
                    "the worker must be in the initial PID namespace",
                ));
            }
            let mut builder = ObjectBuilder::default();
            let object = builder
                .open_memory(include_bytes!(concat!(
                    env!("OUT_DIR"),
                    "/mtu_topology.bpf.o"
                )))
                .and_then(|open| open.load())
                .map_err(probe_unavailable)?;
            let map = {
                let map = object
                    .maps()
                    .find(|map| map.name() == "observation")
                    .ok_or_else(|| probe_unavailable("missing observation map"))?;
                MapHandle::try_from(&map).map_err(probe_unavailable)?
            };
            let program = object
                .progs_mut()
                .find(|program| program.name() == "observe_adjacency")
                .ok_or_else(|| probe_unavailable("missing adjacency probe"))?;
            let link = program.attach_trace().map_err(probe_unavailable)?;
            Ok(Self { _link: link, map })
        }

        pub(super) fn arm(&self, target: &InterfaceId) -> Result<[u8; VALUE_LEN], BackendError> {
            // SAFETY: gettid has no pointer arguments and identifies this worker.
            let tid = unsafe { libc::gettid() } as u32;
            let inode = u32::try_from(target.namespace.inode)
                .map_err(|_| probe_unavailable("network namespace inode is out of range"))?;
            let request = [tid, target.index, inode, 0, 0, 0].map(u32::to_ne_bytes);
            let mut value = [0; VALUE_LEN];
            value.copy_from_slice(request.as_flattened());
            self.map
                .update(&KEY, &value, MapFlags::ANY)
                .map_err(probe_unavailable)?;
            Ok(value)
        }

        pub(super) fn disarm(
            &self,
            trigger: [u8; VALUE_LEN],
            target: &InterfaceId,
            expected_mtu: u32,
        ) -> Result<(), BackendError> {
            let observed = self.map.lookup(&KEY, MapFlags::ANY);
            self.map
                .update(&KEY, &[0; VALUE_LEN], MapFlags::ANY)
                .map_err(probe_unavailable)?;
            let raw = observed
                .map_err(probe_unavailable)?
                .ok_or_else(|| probe_unavailable("no observation map entry"))?;
            let raw: [u8; VALUE_LEN] = raw
                .try_into()
                .map_err(|_| probe_unavailable("invalid observation map size"))?;
            check_observation(raw, trigger, target, expected_mtu)?;
            check_proc_consumers()
        }
    }

    fn check_observation(
        raw: [u8; VALUE_LEN],
        trigger: [u8; VALUE_LEN],
        target: &InterfaceId,
        expected_mtu: u32,
    ) -> Result<(), BackendError> {
        let words: [u32; 6] =
            std::array::from_fn(|i| u32::from_ne_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap()));
        let [_, _, _, hits, mtu, flags] = words;
        if raw[..12] != trigger[..12] || hits != 1 {
            return Err(probe_unavailable(
                "no unique sample for the namespace worker's link query",
            ));
        }
        if mtu != expected_mtu {
            return Err(BackendError::new(
                BackendErrorKind::StaleState,
                format!(
                    "MTU on {} changed during the dependency check. Plan again",
                    target.name
                ),
            ));
        }
        if flags & HAS_ADJACENT_LINK != 0 {
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                format!(
                    "The kernel reports an upper or lower link for {}. MTU effects on dependent links are unsupported",
                    target.name
                ),
            ));
        }
        if flags & HAS_DRIVER_MTU_SETTER != 0 {
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                format!(
                    "The driver for {} has a device-specific MTU setter whose effects are unsupported",
                    target.name
                ),
            ));
        }
        if flags & HAS_TIPC_BEARER != 0 {
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                format!(
                    "The link {} has a TIPC bearer whose MTU effects are unsupported",
                    target.name
                ),
            ));
        }
        if flags & HAS_DEVICE_PROTOCOL_HANDLERS != 0 {
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                format!(
                    "Cannot rule out MTU effects from device-bound Ethernet protocol handlers on {}",
                    target.name
                ),
            ));
        }
        if flags & HAS_KERNEL_RDMA_MTU_CONSUMERS != 0 {
            return Err(rdma_mtu_consumers_unsupported());
        }
        if flags != 0 {
            return Err(probe_unavailable("unrecognized topology observation flags"));
        }
        Ok(())
    }

    fn check_proc_consumers() -> Result<(), BackendError> {
        let proc = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open("/proc")
            .map_err(|error| proc_unavailable("/proc", error))?;
        check_procfs(&proc).map_err(|error| proc_unavailable("/proc", error))?;
        let inode = proc
            .metadata()
            .map_err(|error| proc_unavailable("/proc", error))?
            .ino();
        if inode != PROCFS_ROOT_INO {
            return Err(probe_unavailable("/proc must be a procfs root"));
        }

        // RXE and eRDMA track bindings independently of link adjacency. The
        // global module inventory complements the BTF check for built-ins.
        let mut text = String::new();
        match open_proc_entry(&proc, c"modules", 0, RESOLVE_NO_SYMLINKS) {
            Ok(mut modules) => {
                modules
                    .read_to_string(&mut text)
                    .map_err(|error| proc_unavailable("/proc/modules", error))?;
                if has_rdma_mtu_modules(&text)? {
                    return Err(rdma_mtu_consumers_unsupported());
                }
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                check_module_support_absent(&proc)?;
            }
            Err(error) => return Err(proc_unavailable("/proc/modules", error)),
        }

        // The thread-self symlink selects the namespace of this worker.
        // Open the directory first so a missing PPPoE file is unambiguous.
        let net = open_proc_entry(
            &proc,
            c"thread-self/net",
            libc::O_DIRECTORY,
            RESOLVE_NO_MAGICLINKS,
        )
        .map_err(|error| proc_unavailable("/proc/thread-self/net", error))?;
        let mut pppoe = match open_proc_entry(&net, c"pppoe", 0, RESOLVE_NO_SYMLINKS) {
            Ok(file) => file,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
            Err(error) => return Err(proc_unavailable("/proc/thread-self/net/pppoe", error)),
        };
        text.clear();
        pppoe
            .read_to_string(&mut text)
            .map_err(|error| proc_unavailable("/proc/thread-self/net/pppoe", error))?;
        check_pppoe_inventory(&text)
    }

    fn check_module_support_absent(proc: &File) -> Result<(), BackendError> {
        // A procfs mounted with subset=pid hides both modules and sys/kernel.
        // With sysctl visible, a kernel with CONFIG_MODULES exposes modprobe.
        let kernel = open_proc_entry(proc, c"sys/kernel", libc::O_DIRECTORY, RESOLVE_NO_SYMLINKS)
            .map_err(|error| proc_unavailable("/proc/sys/kernel", error))?;
        match open_proc_entry(&kernel, c"modprobe", 0, RESOLVE_NO_SYMLINKS) {
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            Err(error) => Err(proc_unavailable("/proc/sys/kernel/modprobe", error)),
            Ok(_) => Err(proc_unavailable(
                "/proc/modules",
                "module support is present but the inventory is missing",
            )),
        }
    }

    fn check_procfs(file: &File) -> io::Result<()> {
        // SAFETY: fstatfs fills the plain statfs structure for the open fd.
        let mut filesystem: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(file.as_raw_fd(), &mut filesystem) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // The width of f_type and PROC_SUPER_MAGIC differs between targets.
        #[allow(clippy::unnecessary_cast)]
        let procfs = filesystem.f_type as i64 == libc::PROC_SUPER_MAGIC as i64;
        if !procfs {
            return Err(io::Error::other("expected a procfs file"));
        }
        Ok(())
    }

    fn open_proc_entry(
        parent: &File,
        path: &CStr,
        flags: libc::c_int,
        resolve: u64,
    ) -> io::Result<File> {
        // SAFETY: open_how is a plain UAPI structure with zero default fields.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | flags) as u64;
        how.resolve = RESOLVE_NO_XDEV | resolve;
        // SAFETY: the parent fd, NUL-terminated path and sized open_how are valid.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                parent.as_raw_fd(),
                path.as_ptr(),
                &how,
                std::mem::size_of_val(&how),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful openat2 returns an owned file descriptor.
        let file = unsafe { File::from_raw_fd(fd as libc::c_int) };
        check_procfs(&file)?;
        Ok(file)
    }

    fn has_rdma_mtu_modules(modules: &str) -> Result<bool, BackendError> {
        let malformed = || proc_unavailable("/proc/modules", "incomplete module inventory");
        if !modules.is_empty() && !modules.ends_with('\n') {
            return Err(malformed());
        }
        let mut found = false;
        for line in modules.lines() {
            let mut fields = line.split_ascii_whitespace();
            let module = fields.next().ok_or_else(malformed)?;
            if fields.count() < 5 {
                return Err(malformed());
            }
            found |= matches!(module, "rdma_rxe" | "erdma");
        }
        Ok(found)
    }

    fn check_pppoe_inventory(pppoe: &str) -> Result<(), BackendError> {
        let Some(sessions) = pppoe.strip_prefix("Id       Address              Device\n") else {
            return Err(proc_unavailable(
                "/proc/thread-self/net/pppoe",
                "invalid PPPoE inventory",
            ));
        };
        // The kernel prints the session's original device name even after a
        // rename, so any session in this namespace makes the proof incomplete.
        if !sessions.is_empty() {
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                "The network namespace has PPPoE sessions that an MTU change could disconnect",
            ));
        }
        Ok(())
    }

    fn rdma_mtu_consumers_unsupported() -> BackendError {
        BackendError::new(
            BackendErrorKind::UnsupportedOperation,
            "The kernel has RDMA MTU consumers (RXE/eRDMA) enabled. Their effects cannot be ruled out across network namespaces",
        )
    }

    fn proc_unavailable(path: &str, error: impl std::fmt::Display) -> BackendError {
        probe_unavailable(format!("cannot verify {path} ({error})"))
    }

    fn probe_unavailable(error: impl std::fmt::Display) -> BackendError {
        BackendError::new(
            BackendErrorKind::UnsupportedOperation,
            format!("MTU topology observation unavailable ({error})"),
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use netfyr_state::plan::NamespaceId;

        #[test]
        fn topology_requires_one_matching_sample_from_the_expected_query() {
            let target = InterfaceId {
                namespace: NamespaceId {
                    device: 4,
                    inode: 42,
                },
                index: 7,
                name: "eth0".into(),
                mac: None,
                device_type: "ethernet".into(),
                generation: 3,
            };
            let encode = |words: [u32; 6]| -> [u8; VALUE_LEN] {
                let words = words.map(u32::to_ne_bytes);
                words.as_flattened().try_into().unwrap()
            };
            let trigger = encode([18, 7, 42, 0, 0, 0]);
            assert!(
                check_observation(encode([18, 7, 42, 1, 1500, 0]), trigger, &target, 1500).is_ok()
            );
            for sample in [
                [18, 7, 42, 0, 1500, 0],
                [18, 7, 42, 2, 1500, 0],
                [19, 7, 42, 1, 1500, 0],
                [18, 8, 42, 1, 1500, 0],
                [18, 7, 41, 1, 1500, 0],
                [18, 7, 42, 1, 1500, 1],
                [18, 7, 42, 1, 1500, 2],
                [18, 7, 42, 1, 1500, 4],
                [18, 7, 42, 1, 1500, 64],
            ] {
                let error = check_observation(encode(sample), trigger, &target, 1500).unwrap_err();
                assert_eq!(
                    error.kind,
                    BackendErrorKind::UnsupportedOperation,
                    "{sample:?}"
                );
            }
            for (flags, reason) in [
                (HAS_TIPC_BEARER, "TIPC bearer"),
                (
                    HAS_DEVICE_PROTOCOL_HANDLERS,
                    "device-bound Ethernet protocol handlers",
                ),
                (
                    HAS_TIPC_BEARER | HAS_DEVICE_PROTOCOL_HANDLERS,
                    "TIPC bearer",
                ),
                (HAS_KERNEL_RDMA_MTU_CONSUMERS, "RDMA MTU consumers"),
            ] {
                let error =
                    check_observation(encode([18, 7, 42, 1, 1500, flags]), trigger, &target, 1500)
                        .unwrap_err();
                assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
                assert!(error.to_string().contains(reason), "{error}");
            }
            let error = check_observation(encode([18, 7, 42, 1, 1400, 0]), trigger, &target, 1500)
                .unwrap_err();
            assert_eq!(error.kind, BackendErrorKind::StaleState);
        }

        #[test]
        fn module_inventory_requires_complete_rows_and_matches_exact_rdma_names() {
            assert!(!has_rdma_mtu_modules("").unwrap());
            assert!(has_rdma_mtu_modules("rdma_rxe 4096 0 - Unloading 0x0\n").unwrap());
            assert!(has_rdma_mtu_modules("erdma 4096 0 - Loading 0x0\n").unwrap());
            assert!(!has_rdma_mtu_modules("rdma_rxe_extra 4096 0 rdma_rxe, Live 0x0\n").unwrap());
            assert!(has_rdma_mtu_modules("rdma_rxe 4096 0 - Live 0x0").is_err());
            assert!(has_rdma_mtu_modules("ib_core 4096\n").is_err());
        }

        #[test]
        fn pppoe_inventory_accepts_only_an_empty_session_list() {
            assert!(check_pppoe_inventory("").is_err());
            assert!(check_pppoe_inventory("Id       Address              Device\n").is_ok());
            let error = check_pppoe_inventory(
                "Id       Address              Device\n00000112 00:11:22:33:44:55 oldeth0\n",
            )
            .unwrap_err();
            assert!(error.to_string().contains("PPPoE sessions"));
        }
    }
}
