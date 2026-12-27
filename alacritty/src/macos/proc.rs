use std::collections::{HashSet, VecDeque};
use std::ffi::{CStr, CString, IntoStringError};
use std::fmt::{self, Display, Formatter};
use std::io;
use std::mem::{self, MaybeUninit};
use std::os::raw::{c_int, c_void};
use std::path::{Path, PathBuf};

/// Error during working directory retrieval.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),

    /// Error converting into utf8 string.
    IntoString(IntoStringError),

    /// Expected return size didn't match libproc's.
    InvalidSize,
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::InvalidSize => None,
            Error::Io(err) => err.source(),
            Error::IntoString(err) => err.source(),
        }
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidSize => write!(f, "Invalid proc_pidinfo return size"),
            Error::Io(err) => write!(f, "Error getting current working directory: {}", err),
            Error::IntoString(err) => {
                write!(f, "Error when parsing current working directory: {}", err)
            },
        }
    }
}

impl From<io::Error> for Error {
    fn from(val: io::Error) -> Self {
        Error::Io(val)
    }
}

impl From<IntoStringError> for Error {
    fn from(val: IntoStringError) -> Self {
        Error::IntoString(val)
    }
}

/// Return the direct children of `parent_pid`.
///
/// Uses `proc_listpids(PROC_PPID_ONLY, ppid, …)` which enumerates the
/// kernel's PIDs whose ppid matches. This is more reliable than checking
/// the TTY's foreground process group, because TUIs like Codex/Copilot may
/// share their parent shell's process group while still being children.
pub fn list_children(parent_pid: c_int) -> Vec<c_int> {
    // First call with a null buffer asks the kernel how many bytes it needs.
    let needed = unsafe {
        sys::proc_listpids(sys::PROC_PPID_ONLY, parent_pid as u32, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return Vec::new();
    }

    let count = (needed as usize) / std::mem::size_of::<c_int>();
    // Add slack — the set of children can grow between the size query and the read.
    let mut buf: Vec<c_int> = vec![0; count + 8];
    let buf_bytes = (buf.len() * std::mem::size_of::<c_int>()) as c_int;
    let actual = unsafe {
        sys::proc_listpids(
            sys::PROC_PPID_ONLY,
            parent_pid as u32,
            buf.as_mut_ptr() as *mut c_void,
            buf_bytes,
        )
    };
    if actual <= 0 {
        return Vec::new();
    }
    let n = (actual as usize) / std::mem::size_of::<c_int>();
    // The kernel can write trailing zero entries; ignore them.
    buf.into_iter().take(n).filter(|&p| p > 0).collect()
}

/// Return descendants of `parent_pid`, excluding `parent_pid` itself.
///
/// AI CLIs often run through one or more wrapper processes. Walking a bounded
/// tree lets tab activity use one marker for codex, claude, copilot, and their
/// wrapped binaries without chasing unrelated process trees.
pub fn list_descendants(parent_pid: c_int, max_depth: usize) -> Vec<c_int> {
    let mut descendants = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::from([(parent_pid, 0usize)]);
    visited.insert(parent_pid);

    while let Some((pid, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }

        for child in list_children(pid) {
            if !visited.insert(child) {
                continue;
            }

            descendants.push(child);
            queue.push_back((child, depth + 1));
        }
    }

    descendants
}

/// PID of the shell behind a PTY child.
///
/// Without a `terminal.shell` override the PTY child is the root-owned
/// `/usr/bin/login`, which forks the shell and waits on it. Close confirmation,
/// activity polling and session seeds need the shell itself.
pub fn shell_pid(pty_child: c_int) -> c_int {
    resolve_shell_pid(pty_child, pid_path(pty_child).as_deref(), || list_children(pty_child))
}

fn resolve_shell_pid(
    pty_child: c_int,
    path: Option<&Path>,
    children: impl FnOnce() -> Vec<c_int>,
) -> c_int {
    if path != Some(Path::new("/usr/bin/login")) {
        return pty_child;
    }
    // Until `login` has forked there is nothing better to report.
    children().first().copied().unwrap_or(pty_child)
}

/// Return the full filesystem path of the binary backing `pid`, resolving
/// any symlinks the kernel followed at exec time. If an update unlinked the
/// executable, fall back to the launch path saved in `KERN_PROCARGS2`.
/// `None` if the process is gone or unreadable.
///
/// We use this in `cli_resume.rs` to identify AI CLIs whose user-visible
/// command (e.g. `claude`) is a symlink into a version-pinned binary
/// (`/.claude/versions/<x.y.z>`) — `pbi_comm` is set from the resolved
/// basename and so reads as `"2.1.144"`, not `"claude"`. The binary path
/// keeps the full prefix and is the only reliable signal.
pub fn pid_path(pid: c_int) -> Option<std::path::PathBuf> {
    // PROC_PIDPATHINFO_MAXSIZE is 4 * MAXPATHLEN = 4096 on macOS.
    let mut buf = vec![0u8; 4096];
    let n = unsafe { sys::proc_pidpath(pid, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        // npm can remove a running Codex binary during an upgrade. Its vnode
        // path is then unavailable, but the kernel still has the launch path.
        let args = process_args(pid)?;
        let executable = args.get(mem::size_of::<c_int>()..)?;
        let end = executable.iter().position(|&byte| byte == 0)?;
        let path = std::str::from_utf8(&executable[..end]).ok()?;
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    buf.truncate(n as usize);
    let s = std::str::from_utf8(&buf).ok()?.trim_end_matches('\0');
    if s.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(s))
}

/// Return the short executable name of `pid` (`pbi_comm`, capped at 15 chars
/// by the kernel). `None` if the process can't be queried.
///
/// Currently unused — `cli_resume.rs` switched to `pid_path` after we
/// learned `pbi_comm` returns the symlink-resolved basename (e.g.
/// `"2.1.146"` for claude, not `"claude"`). Kept available for future
/// callers that want the truncated name regardless.
#[allow(dead_code)]
pub fn comm(pid: c_int) -> Option<String> {
    let mut info = MaybeUninit::<sys::proc_bsdinfo>::uninit();
    let size = mem::size_of::<sys::proc_bsdinfo>() as c_int;
    let res = unsafe {
        sys::proc_pidinfo(pid, sys::PROC_PIDTBSDINFO, 0, info.as_mut_ptr() as *mut c_void, size)
    };
    if res != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    // `pbi_comm` is NUL-padded; build a Rust string from it safely.
    let bytes: Vec<u8> = info.pbi_comm.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8(bytes).ok()
}

/// Wall-clock time (Unix seconds) when `pid` started, via the kernel's
/// `pbi_start_tvsec`. `None` on any error.
///
/// Currently unused — `cli_resume.rs` used to join codex processes to their
/// rollout files by start-time proximity, but that heuristic breaks for
/// resumed sessions (see [`open_file_paths`]). Kept available for future
/// callers that want process age.
#[allow(dead_code)]
pub fn start_tvsec(pid: c_int) -> Option<u64> {
    let mut info = MaybeUninit::<sys::proc_bsdinfo>::uninit();
    let size = mem::size_of::<sys::proc_bsdinfo>() as c_int;
    let res = unsafe {
        sys::proc_pidinfo(pid, sys::PROC_PIDTBSDINFO, 0, info.as_mut_ptr() as *mut c_void, size)
    };
    if res != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some(info.pbi_start_tvsec)
}

/// Read the kernel's saved executable path, argv, and environment. Shared by
/// executable identification and explicit resume-argument parsing; callers
/// only expose the path, argv, or one named variable, never the environment.
fn process_args(pid: c_int) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut buf = vec![0u8; 256 * 1024];
    let mut len = buf.len();
    let res = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as u32,
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if res != 0 || len <= std::mem::size_of::<c_int>() {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

/// Split a `KERN_PROCARGS2` buffer into `argc` and the NUL-terminated fields
/// after the saved executable path: `argc` arguments, then the environment.
fn procargs_fields(buf: &[u8]) -> Option<(usize, impl Iterator<Item = &[u8]>)> {
    let (argc, rest) = buf.split_first_chunk::<{ mem::size_of::<c_int>() }>()?;
    let argc = usize::try_from(c_int::from_ne_bytes(*argc)).ok()?;
    // The saved executable path and its NUL padding precede argv.
    let rest = &rest[rest.iter().position(|&byte| byte == 0)?..];
    let rest = &rest[rest.iter().position(|&byte| byte != 0)?..];
    // One field per NUL: an empty argument is a field of its own.
    Some((argc, rest.split(|&byte| byte == 0)))
}

/// Return the process argv, excluding the environment and saved executable path.
pub fn argv(pid: c_int) -> Option<Vec<String>> {
    let buf = process_args(pid)?;
    let (argc, fields) = procargs_fields(&buf)?;
    let args: Vec<String> =
        fields.take(argc).map(|field| String::from_utf8_lossy(field).into_owned()).collect();

    (!args.is_empty()).then_some(args)
}

/// Return one variable from the environment `pid` was started with.
pub fn env_var(pid: c_int, name: &str) -> Option<String> {
    let buf = process_args(pid)?;
    let (argc, fields) = procargs_fields(&buf)?;
    // The environment ends at the first empty field.
    fields
        .skip(argc)
        .take_while(|field| !field.is_empty())
        .find_map(|field| field.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
        .map(|value| String::from_utf8_lossy(value).into_owned())
}

/// Return the filesystem paths of every regular file `pid` currently holds
/// open. Silently skips fds that aren't vnodes or that vanish mid-walk.
///
/// This is the authoritative way to tie a process to the session file it
/// owns. `cli_resume.rs` uses it for codex, which writes no PID-keyed
/// metadata: joining a codex PID to its rollout `.jsonl` by start-time
/// proximity fails outright for resumed conversations, because codex appends
/// to the ORIGINAL rollout rather than creating a new one — so the filename
/// timestamp is the birth of the conversation, often days before the process.
/// The open fd has no such skew.
pub fn open_file_paths(pid: c_int) -> Vec<PathBuf> {
    // First call with a null buffer asks the kernel how many bytes it needs.
    let needed =
        unsafe { sys::proc_pidinfo(pid, sys::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return Vec::new();
    }

    let count = needed as usize / mem::size_of::<sys::proc_fdinfo>();
    // Add slack — the fd table can grow between the size query and the read.
    let mut buf: Vec<sys::proc_fdinfo> =
        vec![sys::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; count + 16];
    let buf_bytes = (buf.len() * mem::size_of::<sys::proc_fdinfo>()) as c_int;
    let actual = unsafe {
        sys::proc_pidinfo(pid, sys::PROC_PIDLISTFDS, 0, buf.as_mut_ptr() as *mut c_void, buf_bytes)
    };
    if actual <= 0 {
        return Vec::new();
    }
    let n = actual as usize / mem::size_of::<sys::proc_fdinfo>();

    let size = mem::size_of::<sys::vnode_fdinfowithpath>() as c_int;
    let mut paths = Vec::new();
    for entry in buf.iter().take(n) {
        if entry.proc_fdtype != sys::PROX_FDTYPE_VNODE {
            continue;
        }
        let mut info = MaybeUninit::<sys::vnode_fdinfowithpath>::uninit();
        let res = unsafe {
            sys::proc_pidfdinfo(
                pid,
                entry.proc_fd,
                sys::PROC_PIDFDVNODEPATHINFO,
                info.as_mut_ptr() as *mut c_void,
                size,
            )
        };
        // A closed/replaced fd returns a short read; skip rather than fail the walk.
        if res != size {
            continue;
        }
        let info = unsafe { info.assume_init() };
        let c_str = unsafe { CStr::from_ptr(info.pvip.vip_path.as_ptr()) };
        match c_str.to_str() {
            Ok(s) if !s.is_empty() => paths.push(PathBuf::from(s)),
            _ => continue,
        }
    }
    paths
}

pub fn cwd(pid: c_int) -> Result<PathBuf, Error> {
    let mut info = MaybeUninit::<sys::proc_vnodepathinfo>::uninit();
    let info_ptr = info.as_mut_ptr() as *mut c_void;
    let size = mem::size_of::<sys::proc_vnodepathinfo>() as c_int;

    let c_str = unsafe {
        let pidinfo_size = sys::proc_pidinfo(pid, sys::PROC_PIDVNODEPATHINFO, 0, info_ptr, size);
        match pidinfo_size {
            c if c < 0 => return Err(io::Error::last_os_error().into()),
            s if s != size => return Err(Error::InvalidSize),
            _ => CStr::from_ptr(info.assume_init().pvi_cdir.vip_path.as_ptr()),
        }
    };

    Ok(CString::from(c_str).into_string().map(PathBuf::from)?)
}

/// Bindings for libproc.
#[allow(non_camel_case_types)]
mod sys {
    use std::os::raw::{c_char, c_int, c_longlong, c_void};

    pub const PROC_PIDVNODEPATHINFO: c_int = 9;
    pub const PROC_PIDTBSDINFO: c_int = 3;
    pub const PROC_PIDLISTFDS: c_int = 1;

    /// `proc_pidfdinfo` flavor: vnode info plus the resolved path.
    pub const PROC_PIDFDVNODEPATHINFO: c_int = 2;

    /// `proc_fdinfo.proc_fdtype` for a vnode (regular file, dir, …).
    pub const PROX_FDTYPE_VNODE: u32 = 1;

    /// `proc_listpids` selector: return PIDs whose parent matches `typeinfo`.
    pub const PROC_PPID_ONLY: u32 = 6;

    // Process states from <sys/proc.h>.
    type gid_t = c_int;
    type off_t = c_longlong;
    type uid_t = c_int;
    type fsid_t = fsid;

    #[repr(C)]
    #[derive(Debug, Copy, Clone)]
    pub struct fsid {
        pub val: [i32; 2usize],
    }

    #[repr(C)]
    #[derive(Debug, Copy, Clone)]
    pub struct vinfo_stat {
        pub vst_dev: u32,
        pub vst_mode: u16,
        pub vst_nlink: u16,
        pub vst_ino: u64,
        pub vst_uid: uid_t,
        pub vst_gid: gid_t,
        pub vst_atime: i64,
        pub vst_atimensec: i64,
        pub vst_mtime: i64,
        pub vst_mtimensec: i64,
        pub vst_ctime: i64,
        pub vst_ctimensec: i64,
        pub vst_birthtime: i64,
        pub vst_birthtimensec: i64,
        pub vst_size: off_t,
        pub vst_blocks: i64,
        pub vst_blksize: i32,
        pub vst_flags: u32,
        pub vst_gen: u32,
        pub vst_rdev: u32,
        pub vst_qspare: [i64; 2usize],
    }

    #[repr(C)]
    #[derive(Debug, Copy, Clone)]
    pub struct vnode_info {
        pub vi_stat: vinfo_stat,
        pub vi_type: c_int,
        pub vi_pad: c_int,
        pub vi_fsid: fsid_t,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct vnode_info_path {
        pub vip_vi: vnode_info,
        pub vip_path: [c_char; 1024usize],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct proc_vnodepathinfo {
        pub pvi_cdir: vnode_info_path,
        pub pvi_rdir: vnode_info_path,
    }

    /// One entry of the `PROC_PIDLISTFDS` array.
    #[repr(C)]
    #[derive(Debug, Copy, Clone)]
    pub struct proc_fdinfo {
        pub proc_fd: i32,
        pub proc_fdtype: u32,
    }

    #[repr(C)]
    #[derive(Debug, Copy, Clone)]
    pub struct proc_fileinfo {
        pub fi_openflags: u32,
        pub fi_status: u32,
        pub fi_offset: off_t,
        pub fi_type: i32,
        pub fi_guardflags: u32,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct vnode_fdinfowithpath {
        pub pfi: proc_fileinfo,
        pub pvip: vnode_info_path,
    }

    /// Layout matches `struct proc_bsdinfo` from `<sys/proc_info.h>`. We only
    /// read `pbi_status`; the other fields are present to keep the struct's
    /// size correct (proc_pidinfo validates the buffer size against this).
    #[repr(C)]
    #[derive(Copy, Clone)]
    pub struct proc_bsdinfo {
        pub pbi_flags: u32,
        pub pbi_status: u32,
        pub pbi_xstatus: u32,
        pub pbi_pid: u32,
        pub pbi_ppid: u32,
        pub pbi_uid: uid_t,
        pub pbi_gid: gid_t,
        pub pbi_ruid: uid_t,
        pub pbi_rgid: gid_t,
        pub pbi_svuid: uid_t,
        pub pbi_svgid: gid_t,
        pub rfu_1: u32,
        pub pbi_comm: [c_char; 16],
        pub pbi_name: [c_char; 32],
        pub pbi_nfiles: u32,
        pub pbi_pgid: u32,
        pub pbi_pjobc: u32,
        pub e_tdev: u32,
        pub e_tpgid: u32,
        pub pbi_nice: i32,
        pub pbi_start_tvsec: u64,
        pub pbi_start_tvusec: u64,
    }

    unsafe extern "C" {
        pub fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;

        pub fn proc_pidfdinfo(
            pid: c_int,
            fd: c_int,
            flavor: c_int,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;

        pub fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;

        pub fn proc_listpids(
            r#type: u32,
            typeinfo: u32,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use std::io::{BufRead, Write};
    use std::path::Path;
    use std::{env, process};

    #[test]
    fn shell_pid_looks_past_the_login_wrapper_only() {
        let login = Some(Path::new("/usr/bin/login"));
        assert_eq!(resolve_shell_pid(10, login, || vec![11]), 11);
        assert_eq!(resolve_shell_pid(10, login, Vec::new), 10);
        assert_eq!(resolve_shell_pid(10, Some(Path::new("/bin/zsh")), || vec![11]), 10);
        assert_eq!(resolve_shell_pid(10, None, || vec![11]), 10);
    }

    pub(crate) fn spawn_test_executable(path: &Path, rollout: Option<&Path>) -> process::Child {
        copy_test_executable(path);
        spawn_copied_executable(&path.canonicalize().unwrap(), rollout, None)
    }

    pub(crate) fn spawn_test_executable_with_env(
        path: &Path,
        rollout: &Path,
        env: (&str, &str),
    ) -> process::Child {
        copy_test_executable(path);
        spawn_copied_executable(&path.canonicalize().unwrap(), Some(rollout), Some(env))
    }

    /// Copy the test binary to `binary` and exec it through `launch` (e.g. a
    /// symlink, which the kernel saves unresolved in `KERN_PROCARGS2`).
    pub(crate) fn spawn_test_executable_at(
        binary: &Path,
        launch: &Path,
        rollout: Option<&Path>,
    ) -> process::Child {
        copy_test_executable(binary);
        spawn_copied_executable(launch, rollout, None)
    }

    fn copy_test_executable(path: &Path) {
        // Copy our ad-hoc-signed test binary. Relocating Apple platform binaries
        // such as /bin/sleep can make AMFI kill them before they reach main.
        std::fs::copy(env::current_exe().unwrap(), path).unwrap();
    }

    fn spawn_copied_executable(
        launch: &Path,
        rollout: Option<&Path>,
        env: Option<(&str, &str)>,
    ) -> process::Child {
        let mut command = process::Command::new(launch);
        command
            .args([
                "--exact",
                "macos::proc::tests::executable_removal_child",
                "--ignored",
                "--nocapture",
            ])
            .env("ALACRITTY_TEST_EXECUTABLE_REMOVAL", "1")
            .env_remove("ALACRITTY_TEST_ROLLOUT")
            .env_remove("CODEX_HOME")
            .envs(env)
            .stdin(process::Stdio::piped())
            .stdout(process::Stdio::piped());
        if let Some(rollout) = rollout {
            command.env("ALACRITTY_TEST_ROLLOUT", rollout);
        }
        let mut child = command.spawn().unwrap();
        let ready = std::io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap() == "ready");
        assert!(ready, "fixture exited before opening its rollout");
        child
    }

    #[test]
    #[ignore = "subprocess fixture for executable-removal tests"]
    fn executable_removal_child() {
        if env::var("ALACRITTY_TEST_EXECUTABLE_REMOVAL").as_deref() != Ok("1") {
            return;
        }
        let _rollout =
            env::var_os("ALACRITTY_TEST_ROLLOUT").map(|path| std::fs::File::open(path).unwrap());
        println!("ready");
        std::io::stdout().flush().unwrap();
        std::io::stdin().read_line(&mut String::new()).unwrap();
    }

    #[test]
    fn argv_and_env_var_keep_empty_arguments() {
        let mut child = process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "macos::proc::tests::executable_removal_child", "--ignored", ""])
            .arg("--nocapture")
            .env("ALACRITTY_TEST_EXECUTABLE_REMOVAL", "1")
            .env("ALACRITTY_TEST_ENV_VAR", "a=b c")
            .env_remove("ALACRITTY_TEST_ROLLOUT")
            .stdin(process::Stdio::piped())
            .stdout(process::Stdio::piped())
            .spawn()
            .unwrap();
        let ready = std::io::BufReader::new(child.stdout.take().unwrap())
            .lines()
            .any(|line| line.unwrap() == "ready");
        let pid = child.id() as i32;
        let value = super::env_var(pid, "ALACRITTY_TEST_ENV_VAR");
        let prefix = super::env_var(pid, "ALACRITTY_TEST_ENV");
        let args = super::argv(pid).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready, "fixture exited early");
        assert_eq!(value.as_deref(), Some("a=b c"));
        assert_eq!(prefix, None);
        // No environment entry is read as an argument.
        assert_eq!(
            args[1..],
            [
                "--exact",
                "macos::proc::tests::executable_removal_child",
                "--ignored",
                "",
                "--nocapture"
            ]
        );
    }

    #[test]
    fn cwd_matches_current_dir() {
        assert_eq!(cwd(process::id() as i32).ok(), env::current_dir().ok());
    }

    #[test]
    fn pid_path_survives_executable_removal() {
        // npm replaces and unlinks the old vendor binary while Codex keeps running.
        let tmp = tempfile::TempDir::new().unwrap();
        let executable = tmp.path().join("codex");
        let mut child = spawn_test_executable(&executable, None);
        let expected = executable.canonicalize().unwrap();
        let pid = child.id() as i32;
        let before = pid_path(pid);
        std::fs::remove_file(&executable).unwrap();
        let after = pid_path(pid);
        // Always reap our fixture before asserting, including the regression case.
        child.kill().unwrap();
        child.wait().unwrap();

        assert_eq!(before, Some(expected.clone()));
        assert_eq!(after, Some(expected));
    }

    #[test]
    fn open_file_paths_sees_our_own_open_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("held-open.txt");
        std::fs::write(&path, b"x").unwrap();
        let _held = std::fs::File::open(&path).unwrap();

        let paths = open_file_paths(process::id() as i32);
        // Compare canonicalized paths — the kernel reports the resolved path
        // (e.g. /private/var/... for a /var/... TempDir on macOS).
        let want = path.canonicalize().unwrap();
        assert!(
            paths.contains(&want),
            "expected {} among {} open paths",
            want.display(),
            paths.len()
        );
    }
}
