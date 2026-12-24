//! POSIX ACL access control for LS-B publication directories, files, and control socket.
//!
//! Inside the Agave validator process all capabilities except `CAP_DAC_OVERRIDE` are dropped at
//! startup (`CapEff 0x2`), so the plugin cannot transfer file ownership to `consumer_uid`.
//! Instead, objects remain owned by the plugin `euid` with `0700`/`0600` base permissions and an
//! explicit `system.posix_acl_access` extended attribute granting access **only** to `consumer_uid`
//! (with `GROUP_OBJ = ---`, `OTHER = ---`, and `MASK` equal to the granted perm).
//!
//! Ordering invariant: `chmod` / `set_permissions` rewrites the POSIX ACL mask (`st_mode & 0o070`),
//! so every `grant_consumer_access` call must execute **after** the final `chmod`/`set_permissions`
//! on the target object (including after `ensure_private_dir` on reused directories across reloads).

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use solana_shm_accounts::publication::control::current_euid;
use solana_shm_accounts::publication::PublicationError;

#[cfg(target_os = "linux")]
use std::ffi::{CStr, CString};
#[cfg(target_os = "linux")]
use std::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;

/// Kernel xattr name for POSIX access ACLs (NUL-terminated).
#[cfg(target_os = "linux")]
const POSIX_ACL_ACCESS_XATTR: &CStr = c"system.posix_acl_access";

/// Linux `<linux/posix_acl_xattr.h>` `POSIX_ACL_XATTR_VERSION`.
pub(crate) const POSIX_ACL_XATTR_VERSION: u32 = 2;

/// Linux `<linux/posix_acl_xattr.h>` `ACL_UNDEFINED_ID` (`(u32)-1`).
pub(crate) const ACL_UNDEFINED_ID: u32 = 0xFFFF_FFFF;

/// Linux `<linux/posix_acl.h>` entry tags (ordered by ascending numeric value).
pub(crate) const ACL_USER_OBJ: u16 = 0x0001;
pub(crate) const ACL_USER: u16 = 0x0002;
pub(crate) const ACL_GROUP_OBJ: u16 = 0x0004;
pub(crate) const ACL_GROUP: u16 = 0x0008;
pub(crate) const ACL_MASK: u16 = 0x0010;
pub(crate) const ACL_OTHER: u16 = 0x0020;

/// Linux `<linux/posix_acl.h>` permission bits.
pub(crate) const ACL_PERM_NONE: u16 = 0x0000;
pub(crate) const ACL_PERM_RW: u16 = 0x0006; // ACL_READ (4) | ACL_WRITE (2)
pub(crate) const ACL_PERM_RWX: u16 = 0x0007; // ACL_READ (4) | ACL_WRITE (2) | ACL_EXECUTE (1)
const ACL_PERM_VALID_MASK: u16 = 0x0007;

const ACL_XATTR_HEADER_LEN: usize = 4;
const ACL_XATTR_ENTRY_LEN: usize = 8;
const ACL_CONSUMER_ENTRY_COUNT: usize = 5;
pub(crate) const ACL_CONSUMER_XATTR_LEN: usize =
    ACL_XATTR_HEADER_LEN + ACL_CONSUMER_ENTRY_COUNT * ACL_XATTR_ENTRY_LEN;

/// Filesystem object to grant single-UID consumer access to.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum AccessTarget<'a> {
    /// Directory opened with `O_DIRECTORY | O_NOFOLLOW`.
    Dir(&'a File),
    /// Regular file handle (e.g. from `create_new_private_file` or identity-verified `O_NOFOLLOW` open).
    File(&'a File),
    /// Unix domain socket path checked to be a non-symlink socket.
    Socket(&'a Path),
}

impl AccessTarget<'_> {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    const fn granted_perm(self) -> u16 {
        match self {
            Self::Dir(_) => ACL_PERM_RWX,
            Self::File(_) | Self::Socket(_) => ACL_PERM_RW,
        }
    }
}

/// Decoded Linux `posix_acl_xattr_entry`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct PosixAclEntry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

/// Validation failure returned by [`decode_posix_acl_xattr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum AclDecodeError {
    InvalidLength { actual: usize },
    UnsupportedVersion { actual: u32 },
    InvalidTag { tag: u16 },
    UnsortedTag { prev: u16, curr: u16 },
    InvalidPerm { perm: u16 },
    InvalidEntryId { tag: u16, id: u32 },
}

impl fmt::Display for AclDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidLength { actual } => {
                write!(f, "invalid POSIX ACL xattr byte length: {actual}")
            }
            Self::UnsupportedVersion { actual } => {
                write!(f, "unsupported POSIX ACL xattr version: {actual}")
            }
            Self::InvalidTag { tag } => write!(f, "invalid POSIX ACL entry tag: {tag:#06x}"),
            Self::UnsortedTag { prev, curr } => {
                write!(
                    f,
                    "unsorted or duplicate POSIX ACL entry tag order: {prev:#06x} -> {curr:#06x}"
                )
            }
            Self::InvalidPerm { perm } => write!(f, "invalid POSIX ACL perm bits: {perm:#06x}"),
            Self::InvalidEntryId { tag, id } => {
                write!(f, "invalid POSIX ACL entry id {id} for tag {tag:#06x}")
            }
        }
    }
}

impl From<AclDecodeError> for PublicationError {
    fn from(err: AclDecodeError) -> Self {
        Self::Io(io::Error::new(ErrorKind::InvalidData, err.to_string()))
    }
}

/// Encodes the 5-entry `system.posix_acl_access` xattr payload granting `perm` only to the
/// file owner (`USER_OBJ`) and `consumer_uid` (`USER`), with `GROUP_OBJ = ---`, `MASK = perm`,
/// and `OTHER = ---`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn encode_consumer_acl(
    perm: u16,
    consumer_uid: u32,
) -> Result<[u8; ACL_CONSUMER_XATTR_LEN], PublicationError> {
    if (perm & !ACL_PERM_VALID_MASK) != 0 {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            format!("invalid POSIX ACL permission bits: {perm:#06x}"),
        )));
    }
    if consumer_uid == ACL_UNDEFINED_ID {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::InvalidInput,
            "consumer_uid cannot be ACL_UNDEFINED_ID (0xFFFFFFFF)",
        )));
    }

    let entries = [
        PosixAclEntry {
            tag: ACL_USER_OBJ,
            perm,
            id: ACL_UNDEFINED_ID,
        },
        PosixAclEntry {
            tag: ACL_USER,
            perm,
            id: consumer_uid,
        },
        PosixAclEntry {
            tag: ACL_GROUP_OBJ,
            perm: ACL_PERM_NONE,
            id: ACL_UNDEFINED_ID,
        },
        PosixAclEntry {
            tag: ACL_MASK,
            perm,
            id: ACL_UNDEFINED_ID,
        },
        PosixAclEntry {
            tag: ACL_OTHER,
            perm: ACL_PERM_NONE,
            id: ACL_UNDEFINED_ID,
        },
    ];

    let mut out = [0u8; ACL_CONSUMER_XATTR_LEN];
    out[0..4].copy_from_slice(&POSIX_ACL_XATTR_VERSION.to_le_bytes());
    for (idx, entry) in entries.iter().enumerate() {
        let off = ACL_XATTR_HEADER_LEN + idx * ACL_XATTR_ENTRY_LEN;
        out[off..off + 2].copy_from_slice(&entry.tag.to_le_bytes());
        out[off + 2..off + 4].copy_from_slice(&entry.perm.to_le_bytes());
        out[off + 4..off + 8].copy_from_slice(&entry.id.to_le_bytes());
    }
    Ok(out)
}

/// Strictly decodes and validates a Linux `system.posix_acl_access` xattr byte slice.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn decode_posix_acl_xattr(bytes: &[u8]) -> Result<Vec<PosixAclEntry>, AclDecodeError> {
    if bytes.len() <= ACL_XATTR_HEADER_LEN
        || !(bytes.len() - ACL_XATTR_HEADER_LEN).is_multiple_of(ACL_XATTR_ENTRY_LEN)
    {
        return Err(AclDecodeError::InvalidLength {
            actual: bytes.len(),
        });
    }

    let version = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if version != POSIX_ACL_XATTR_VERSION {
        return Err(AclDecodeError::UnsupportedVersion { actual: version });
    }

    let entry_count = (bytes.len() - ACL_XATTR_HEADER_LEN) / ACL_XATTR_ENTRY_LEN;
    let mut entries = Vec::with_capacity(entry_count);
    let mut prev: Option<PosixAclEntry> = None;

    let (chunks, remainder) = bytes[ACL_XATTR_HEADER_LEN..].as_chunks::<ACL_XATTR_ENTRY_LEN>();
    debug_assert!(remainder.is_empty());
    for chunk in chunks {
        let tag = u16::from_le_bytes([chunk[0], chunk[1]]);
        let perm = u16::from_le_bytes([chunk[2], chunk[3]]);
        let id = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);

        let is_qualifier = match tag {
            ACL_USER_OBJ | ACL_GROUP_OBJ | ACL_MASK | ACL_OTHER => false,
            ACL_USER | ACL_GROUP => true,
            _ => return Err(AclDecodeError::InvalidTag { tag }),
        };

        if (perm & !ACL_PERM_VALID_MASK) != 0 {
            return Err(AclDecodeError::InvalidPerm { perm });
        }

        if is_qualifier {
            if id == ACL_UNDEFINED_ID {
                return Err(AclDecodeError::InvalidEntryId { tag, id });
            }
        } else if id != ACL_UNDEFINED_ID {
            return Err(AclDecodeError::InvalidEntryId { tag, id });
        }

        if let Some(prev_entry) = prev {
            if tag < prev_entry.tag {
                return Err(AclDecodeError::UnsortedTag {
                    prev: prev_entry.tag,
                    curr: tag,
                });
            }
            if tag == prev_entry.tag && (!is_qualifier || id <= prev_entry.id) {
                return Err(AclDecodeError::UnsortedTag {
                    prev: prev_entry.tag,
                    curr: tag,
                });
            }
        }

        let entry = PosixAclEntry { tag, perm, id };
        prev = Some(entry);
        entries.push(entry);
    }

    Ok(entries)
}

/// Opens an existing directory strictly without following symlinks (`O_DIRECTORY | O_NOFOLLOW`).
pub(crate) fn open_private_dir(path: &Path) -> Result<File, PublicationError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| match err.raw_os_error() {
            Some(libc::ELOOP) => PublicationError::UnsafePath {
                reason: "directory path is a symlink",
            },
            Some(libc::ENOTDIR) => PublicationError::UnsafePath {
                reason: "path exists and is not a directory",
            },
            _ => PublicationError::Io(err),
        })?;
    let meta = file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(PublicationError::UnsafePath {
            reason: "opened descriptor is not a directory",
        });
    }
    Ok(file)
}

/// Grants single-UID consumer access via Linux POSIX ACL (`system.posix_acl_access`), failing
/// closed on any unsupported platform, filesystem, read-back mismatch, or stat mismatch.
pub(crate) fn grant_consumer_access(
    target: AccessTarget<'_>,
    consumer_uid: u32,
) -> Result<(), PublicationError> {
    let euid = current_euid();
    if euid == consumer_uid {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        grant_consumer_access_linux(target, euid, consumer_uid)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = target;
        Err(PublicationError::Io(io::Error::new(
            ErrorKind::Unsupported,
            format!(
                "POSIX ACL consumer access grant (euid={euid}, consumer_uid={consumer_uid}) is only supported on Linux"
            ),
        )))
    }
}

#[cfg(target_os = "linux")]
fn grant_consumer_access_linux(
    target: AccessTarget<'_>,
    euid: u32,
    consumer_uid: u32,
) -> Result<(), PublicationError> {
    let perm = target.granted_perm();
    let expected_acl = encode_consumer_acl(perm, consumer_uid)?;

    match target {
        AccessTarget::Dir(file) => {
            grant_fd_acl_linux(file, libc::S_IFDIR, perm, euid, &expected_acl)
        }
        AccessTarget::File(file) => {
            grant_fd_acl_linux(file, libc::S_IFREG, perm, euid, &expected_acl)
        }
        AccessTarget::Socket(path) => grant_socket_acl_linux(path, perm, euid, &expected_acl),
    }
}

#[cfg(target_os = "linux")]
fn grant_fd_acl_linux(
    file: &File,
    expected_ifmt: libc::mode_t,
    perm: u16,
    euid: u32,
    expected_acl: &[u8; ACL_CONSUMER_XATTR_LEN],
) -> Result<(), PublicationError> {
    let fd = file.as_raw_fd();
    let st_before = fstat_linux(fd)?;
    verify_target_type(st_before.st_mode, expected_ifmt)?;
    if st_before.st_uid != euid {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "target fd owner uid {} does not match current euid {euid}",
                st_before.st_uid
            ),
        )));
    }

    // SAFETY: `fd` is borrowed from live `&File`; `POSIX_ACL_ACCESS_XATTR` is a static
    // NUL-terminated C string; `expected_acl` is a valid readable buffer of exact length
    // `ACL_CONSUMER_XATTR_LEN` (44 bytes).
    let set_rc = unsafe {
        libc::fsetxattr(
            fd,
            POSIX_ACL_ACCESS_XATTR.as_ptr(),
            expected_acl.as_ptr().cast::<libc::c_void>(),
            expected_acl.len(),
            0,
        )
    };
    if set_rc != 0 {
        return Err(PublicationError::Io(io::Error::last_os_error()));
    }

    let mut readback = [0u8; ACL_CONSUMER_XATTR_LEN + 64];
    // SAFETY: `fd` is borrowed from live `&File`; `POSIX_ACL_ACCESS_XATTR` is a static
    // NUL-terminated C string; `readback` is a valid writable stack buffer of length `readback.len()`.
    let got_len = unsafe {
        libc::fgetxattr(
            fd,
            POSIX_ACL_ACCESS_XATTR.as_ptr(),
            readback.as_mut_ptr().cast::<libc::c_void>(),
            readback.len(),
        )
    };
    verify_readback_acl(got_len, &readback, expected_acl)?;

    let st_after = fstat_linux(fd)?;
    verify_post_grant_stat(&st_after, expected_ifmt, perm, euid)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn grant_socket_acl_linux(
    path: &Path,
    perm: u16,
    euid: u32,
    expected_acl: &[u8; ACL_CONSUMER_XATTR_LEN],
) -> Result<(), PublicationError> {
    let c_path =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| PublicationError::UnsafePath {
            reason: "control socket path contains interior NUL byte",
        })?;

    let st_before = lstat_linux(&c_path)?;
    verify_target_type(st_before.st_mode, libc::S_IFSOCK)?;
    if st_before.st_uid != euid {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "socket owner uid {} does not match current euid {euid}",
                st_before.st_uid
            ),
        )));
    }

    // SAFETY: `c_path` and `POSIX_ACL_ACCESS_XATTR` are valid NUL-terminated C strings;
    // `expected_acl` is a valid readable buffer of exact length `ACL_CONSUMER_XATTR_LEN` (44 bytes).
    let set_rc = unsafe {
        libc::lsetxattr(
            c_path.as_ptr(),
            POSIX_ACL_ACCESS_XATTR.as_ptr(),
            expected_acl.as_ptr().cast::<libc::c_void>(),
            expected_acl.len(),
            0,
        )
    };
    if set_rc != 0 {
        return Err(PublicationError::Io(io::Error::last_os_error()));
    }

    let mut readback = [0u8; ACL_CONSUMER_XATTR_LEN + 64];
    // SAFETY: `c_path` and `POSIX_ACL_ACCESS_XATTR` are valid NUL-terminated C strings;
    // `readback` is a valid writable stack buffer of length `readback.len()`.
    let got_len = unsafe {
        libc::lgetxattr(
            c_path.as_ptr(),
            POSIX_ACL_ACCESS_XATTR.as_ptr(),
            readback.as_mut_ptr().cast::<libc::c_void>(),
            readback.len(),
        )
    };
    verify_readback_acl(got_len, &readback, expected_acl)?;

    let st_after = lstat_linux(&c_path)?;
    if st_after.st_dev != st_before.st_dev || st_after.st_ino != st_before.st_ino {
        return Err(PublicationError::UnsafePath {
            reason: "control socket inode changed during ACL grant",
        });
    }
    verify_post_grant_stat(&st_after, libc::S_IFSOCK, perm, euid)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn fstat_linux(fd: libc::c_int) -> Result<libc::stat, PublicationError> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is an open file descriptor and `st.as_mut_ptr()` points to a valid writable
    // `libc::stat` buffer of size `size_of::<libc::stat>()`.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(PublicationError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `libc::fstat` returned 0, so the kernel fully initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(target_os = "linux")]
fn lstat_linux(c_path: &CStr) -> Result<libc::stat, PublicationError> {
    let mut st = MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated C string and `st.as_mut_ptr()` points to a valid
    // writable `libc::stat` buffer of size `size_of::<libc::stat>()`.
    let rc = unsafe { libc::lstat(c_path.as_ptr(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(PublicationError::Io(io::Error::last_os_error()));
    }
    // SAFETY: `libc::lstat` returned 0, so the kernel fully initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(target_os = "linux")]
fn verify_readback_acl(
    got_len: libc::ssize_t,
    readback: &[u8],
    expected_acl: &[u8; ACL_CONSUMER_XATTR_LEN],
) -> Result<(), PublicationError> {
    if got_len < 0 {
        return Err(PublicationError::Io(io::Error::last_os_error()));
    }
    let got_usize = usize::try_from(got_len).map_err(|_| {
        PublicationError::Io(io::Error::new(
            ErrorKind::InvalidData,
            "negative POSIX ACL xattr read-back length",
        ))
    })?;
    if got_usize > readback.len()
        || got_usize != expected_acl.len()
        || &readback[..got_usize] != expected_acl.as_slice()
    {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "POSIX ACL xattr read-back mismatch: expected {} bytes, got {got_usize} bytes",
                expected_acl.len()
            ),
        )));
    }
    let _ = decode_posix_acl_xattr(&readback[..got_usize])?;
    Ok(())
}

#[cfg(target_os = "linux")]
const fn verify_target_type(
    mode: libc::mode_t,
    expected_ifmt: libc::mode_t,
) -> Result<(), PublicationError> {
    let actual_ifmt = mode & libc::S_IFMT;
    if actual_ifmt == libc::S_IFLNK {
        return Err(PublicationError::UnsafePath {
            reason: "ACL target path is a symlink",
        });
    }
    if actual_ifmt != expected_ifmt {
        return Err(PublicationError::UnsafePath {
            reason: "ACL target has unexpected file type",
        });
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_post_grant_stat(
    st: &libc::stat,
    expected_ifmt: libc::mode_t,
    perm: u16,
    euid: u32,
) -> Result<(), PublicationError> {
    verify_target_type(st.st_mode, expected_ifmt)?;
    if (st.st_mode & 0o007) != 0 {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "ACL post-grant stat has non-zero world permissions: mode={:#o}",
                st.st_mode & 0o7777
            ),
        )));
    }
    let mask_bits = (st.st_mode >> 3) & 0o7;
    if mask_bits != u32::from(perm) {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "ACL post-grant group/mask bits mismatch: expected {perm:#o}, got {mask_bits:#o}"
            ),
        )));
    }
    let owner_bits = (st.st_mode >> 6) & 0o7;
    if owner_bits != u32::from(perm) {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("ACL post-grant owner bits mismatch: expected {perm:#o}, got {owner_bits:#o}"),
        )));
    }
    if st.st_uid != euid {
        return Err(PublicationError::Io(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "ACL post-grant owner uid mismatch: expected {euid}, got {}",
                st.st_uid
            ),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use solana_shm_accounts::publication::control::{create_new_private_file, ensure_private_dir};

    use super::*;

    static ACCESS_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct AccessTestDir {
        root: PathBuf,
        sock_path: PathBuf,
    }

    impl AccessTestDir {
        fn new(tag: &str) -> Self {
            let id = ACCESS_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            // Prefer TMPDIR (set by §4.5 verification env to <Y-LS>/target/test-data/publication-v2),
            // falling back to the workspace target dir and never using /tmp.
            let base = std::env::var_os("TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("../target/test-data/publication-v2")
                });
            fs::create_dir_all(&base).expect("create access test base dir");
            let root = base.join(format!("acl-{tag}-{pid}-{id}"));
            if root.exists() {
                let _ = fs::remove_dir_all(&root);
            }
            fs::create_dir_all(&root).expect("create per-test access dir");
            // Keep Unix socket path short for macOS sun_path (104-byte limit).
            let sock_base = PathBuf::from("../target/test-data/publication-v2");
            fs::create_dir_all(&sock_base).expect("create short socket base dir");
            let sock_path = sock_base.join(format!("a-{pid}-{id}.sock"));
            let _ = fs::remove_file(&sock_path);
            Self { root, sock_path }
        }
    }

    impl Drop for AccessTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.sock_path);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn encode_dir_acl_matches_golden_bytes() {
        let encoded = encode_consumer_acl(ACL_PERM_RWX, 1000).expect("encode dir ACL");
        let expected: [u8; ACL_CONSUMER_XATTR_LEN] = [
            // header: version = 2 (LE)
            0x02, 0x00, 0x00, 0x00,
            // ACL_USER_OBJ (0x0001), rwx (0x0007), ACL_UNDEFINED_ID
            0x01, 0x00, 0x07, 0x00, 0xff, 0xff, 0xff, 0xff,
            // ACL_USER (0x0002), rwx (0x0007), uid 1000 (0x0000_03e8 LE)
            0x02, 0x00, 0x07, 0x00, 0xe8, 0x03, 0x00, 0x00,
            // ACL_GROUP_OBJ (0x0004), --- (0x0000), ACL_UNDEFINED_ID
            0x04, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
            // ACL_MASK (0x0010), rwx (0x0007), ACL_UNDEFINED_ID
            0x10, 0x00, 0x07, 0x00, 0xff, 0xff, 0xff, 0xff,
            // ACL_OTHER (0x0020), --- (0x0000), ACL_UNDEFINED_ID
            0x20, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(encoded, expected);

        let decoded = decode_posix_acl_xattr(&encoded).expect("decode golden dir ACL");
        assert_eq!(
            decoded,
            vec![
                PosixAclEntry {
                    tag: ACL_USER_OBJ,
                    perm: ACL_PERM_RWX,
                    id: ACL_UNDEFINED_ID,
                },
                PosixAclEntry {
                    tag: ACL_USER,
                    perm: ACL_PERM_RWX,
                    id: 1000,
                },
                PosixAclEntry {
                    tag: ACL_GROUP_OBJ,
                    perm: ACL_PERM_NONE,
                    id: ACL_UNDEFINED_ID,
                },
                PosixAclEntry {
                    tag: ACL_MASK,
                    perm: ACL_PERM_RWX,
                    id: ACL_UNDEFINED_ID,
                },
                PosixAclEntry {
                    tag: ACL_OTHER,
                    perm: ACL_PERM_NONE,
                    id: ACL_UNDEFINED_ID,
                },
            ]
        );
    }

    #[test]
    fn encode_file_acl_matches_golden_bytes() {
        let encoded = encode_consumer_acl(ACL_PERM_RW, 1000).expect("encode file ACL");
        let expected: [u8; ACL_CONSUMER_XATTR_LEN] = [
            // header: version = 2 (LE)
            0x02, 0x00, 0x00, 0x00,
            // ACL_USER_OBJ (0x0001), rw- (0x0006), ACL_UNDEFINED_ID
            0x01, 0x00, 0x06, 0x00, 0xff, 0xff, 0xff, 0xff,
            // ACL_USER (0x0002), rw- (0x0006), uid 1000 (0x0000_03e8 LE)
            0x02, 0x00, 0x06, 0x00, 0xe8, 0x03, 0x00, 0x00,
            // ACL_GROUP_OBJ (0x0004), --- (0x0000), ACL_UNDEFINED_ID
            0x04, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
            // ACL_MASK (0x0010), rw- (0x0006), ACL_UNDEFINED_ID
            0x10, 0x00, 0x06, 0x00, 0xff, 0xff, 0xff, 0xff,
            // ACL_OTHER (0x0020), --- (0x0000), ACL_UNDEFINED_ID
            0x20, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
        ];
        assert_eq!(encoded, expected);

        let decoded = decode_posix_acl_xattr(&encoded).expect("decode golden file ACL");
        assert_eq!(decoded.len(), 5);
        assert_eq!(decoded[0].perm, ACL_PERM_RW);
        assert_eq!(decoded[1].id, 1000);
        assert_eq!(decoded[2].perm, ACL_PERM_NONE);
        assert_eq!(decoded[3].perm, ACL_PERM_RW);
        assert_eq!(decoded[4].perm, ACL_PERM_NONE);

        let bad_uid = encode_consumer_acl(ACL_PERM_RW, ACL_UNDEFINED_ID)
            .expect_err("ACL_UNDEFINED_ID must be rejected");
        assert!(matches!(bad_uid, PublicationError::Io(_)));
    }

    #[test]
    fn decoder_rejects_wrong_version() {
        let mut buf = encode_consumer_acl(ACL_PERM_RW, 1000).expect("encode");
        for bad_ver in [0u32, 1u32, 3u32, u32::MAX] {
            buf[0..4].copy_from_slice(&bad_ver.to_le_bytes());
            assert_eq!(
                decode_posix_acl_xattr(&buf),
                Err(AclDecodeError::UnsupportedVersion { actual: bad_ver })
            );
        }
    }

    #[test]
    fn decoder_rejects_wrong_length() {
        let valid = encode_consumer_acl(ACL_PERM_RW, 1000).expect("encode");
        assert_eq!(
            decode_posix_acl_xattr(&[]),
            Err(AclDecodeError::InvalidLength { actual: 0 })
        );
        assert_eq!(
            decode_posix_acl_xattr(&valid[..2]),
            Err(AclDecodeError::InvalidLength { actual: 2 })
        );
        assert_eq!(
            decode_posix_acl_xattr(&valid[..4]),
            Err(AclDecodeError::InvalidLength { actual: 4 })
        );
        assert_eq!(
            decode_posix_acl_xattr(&valid[..valid.len() - 1]),
            Err(AclDecodeError::InvalidLength {
                actual: valid.len() - 1
            })
        );
        let mut extended = valid.to_vec();
        extended.push(0);
        assert_eq!(
            decode_posix_acl_xattr(&extended),
            Err(AclDecodeError::InvalidLength {
                actual: valid.len() + 1
            })
        );
    }

    #[test]
    fn decoder_rejects_unsorted_tag_order_and_bad_fields() {
        let valid = encode_consumer_acl(ACL_PERM_RWX, 1000).expect("encode");

        // Swap entry 2 (ACL_GROUP_OBJ=0x04) and entry 3 (ACL_MASK=0x10).
        let mut swapped = valid;
        let off2 = ACL_XATTR_HEADER_LEN + 2 * ACL_XATTR_ENTRY_LEN;
        let off3 = ACL_XATTR_HEADER_LEN + 3 * ACL_XATTR_ENTRY_LEN;
        for i in 0..ACL_XATTR_ENTRY_LEN {
            swapped.swap(off2 + i, off3 + i);
        }
        assert_eq!(
            decode_posix_acl_xattr(&swapped),
            Err(AclDecodeError::UnsortedTag {
                prev: ACL_MASK,
                curr: ACL_GROUP_OBJ,
            })
        );

        // Duplicate singleton tag (ACL_USER_OBJ followed by ACL_USER_OBJ).
        let mut dup_singleton = valid;
        dup_singleton[ACL_XATTR_HEADER_LEN + ACL_XATTR_ENTRY_LEN
            ..ACL_XATTR_HEADER_LEN + 2 * ACL_XATTR_ENTRY_LEN]
            .copy_from_slice(
                &valid[ACL_XATTR_HEADER_LEN..ACL_XATTR_HEADER_LEN + ACL_XATTR_ENTRY_LEN],
            );
        assert_eq!(
            decode_posix_acl_xattr(&dup_singleton),
            Err(AclDecodeError::UnsortedTag {
                prev: ACL_USER_OBJ,
                curr: ACL_USER_OBJ,
            })
        );

        // Invalid tag value.
        let mut bad_tag = valid;
        bad_tag[ACL_XATTR_HEADER_LEN..ACL_XATTR_HEADER_LEN + 2]
            .copy_from_slice(&0x0003u16.to_le_bytes());
        assert_eq!(
            decode_posix_acl_xattr(&bad_tag),
            Err(AclDecodeError::InvalidTag { tag: 0x0003 })
        );

        // Invalid perm bits (> 0o7).
        let mut bad_perm = valid;
        bad_perm[ACL_XATTR_HEADER_LEN + 2..ACL_XATTR_HEADER_LEN + 4]
            .copy_from_slice(&0x0008u16.to_le_bytes());
        assert_eq!(
            decode_posix_acl_xattr(&bad_perm),
            Err(AclDecodeError::InvalidPerm { perm: 0x0008 })
        );

        // Non-undefined id on USER_OBJ.
        let mut bad_id = valid;
        bad_id[ACL_XATTR_HEADER_LEN + 4..ACL_XATTR_HEADER_LEN + 8]
            .copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(
            decode_posix_acl_xattr(&bad_id),
            Err(AclDecodeError::InvalidEntryId {
                tag: ACL_USER_OBJ,
                id: 1000,
            })
        );
    }

    #[test]
    fn same_uid_grant_is_noop() {
        let td = AccessTestDir::new("same-uid");
        let dir_path = td.root.join("dir");
        ensure_private_dir(&dir_path).expect("ensure dir");
        let dir_fd = open_private_dir(&dir_path).expect("open dir");

        let file_path = dir_path.join("file.shm");
        let (file, _id) = create_new_private_file(&file_path, 4096).expect("create file");

        let _listener = UnixListener::bind(&td.sock_path).expect("bind socket");

        let my_uid = current_euid();
        grant_consumer_access(AccessTarget::Dir(&dir_fd), my_uid).expect("dir same-uid noop");
        grant_consumer_access(AccessTarget::File(&file), my_uid).expect("file same-uid noop");
        grant_consumer_access(AccessTarget::Socket(&td.sock_path), my_uid)
            .expect("socket same-uid noop");
    }

    #[test]
    fn open_private_dir_rejects_symlink_and_regular_file() {
        let td = AccessTestDir::new("open-dir-neg");
        let real_dir = td.root.join("real");
        ensure_private_dir(&real_dir).expect("ensure real dir");

        let sym_dir = td.root.join("sym");
        std::os::unix::fs::symlink(&real_dir, &sym_dir).expect("create symlink");
        let err = open_private_dir(&sym_dir).expect_err("symlink must be rejected");
        assert!(matches!(err, PublicationError::UnsafePath { .. }));

        let file_path = td.root.join("regular");
        let (_file, _id) = create_new_private_file(&file_path, 64).expect("create regular file");
        let err = open_private_dir(&file_path).expect_err("regular file must be rejected");
        assert!(matches!(err, PublicationError::UnsafePath { .. }));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_different_uid_returns_unsupported() {
        let td = AccessTestDir::new("non-linux");
        let dir_path = td.root.join("dir");
        ensure_private_dir(&dir_path).expect("ensure dir");
        let dir_fd = open_private_dir(&dir_path).expect("open dir");

        let file_path = dir_path.join("file.shm");
        let (file, _id) = create_new_private_file(&file_path, 4096).expect("create file");

        let _listener = UnixListener::bind(&td.sock_path).expect("bind socket");

        let other_uid = if current_euid() == 1000 { 1001 } else { 1000 };

        for target in [
            AccessTarget::Dir(&dir_fd),
            AccessTarget::File(&file),
            AccessTarget::Socket(&td.sock_path),
        ] {
            let err = grant_consumer_access(target, other_uid)
                .expect_err("different UID on non-Linux must return unsupported error");
            match err {
                PublicationError::Io(io_err) => {
                    assert_eq!(io_err.kind(), ErrorKind::Unsupported);
                }
                other => panic!("expected PublicationError::Io(Unsupported), got {other:?}"),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_grant_acl_readback_mode_and_regrant_after_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let td = AccessTestDir::new("linux-acl");
        let other_uid = if current_euid() == 65534 { 1000 } else { 65534 };

        // 1. Directory grant, read-back, stat mode class bits, and chmod 0700 + re-grant.
        let dir_path = td.root.join("dir");
        ensure_private_dir(&dir_path).expect("ensure dir");
        let dir_fd = open_private_dir(&dir_path).expect("open dir");
        grant_consumer_access(AccessTarget::Dir(&dir_fd), other_uid).expect("grant dir ACL");

        let expected_dir_acl = encode_consumer_acl(ACL_PERM_RWX, other_uid).expect("encode dir");
        let mut dir_buf = [0u8; ACL_CONSUMER_XATTR_LEN + 64];
        // SAFETY: `dir_fd` is open, `POSIX_ACL_ACCESS_XATTR` is NUL-terminated, `dir_buf` is valid.
        let dir_n = unsafe {
            libc::fgetxattr(
                dir_fd.as_raw_fd(),
                POSIX_ACL_ACCESS_XATTR.as_ptr(),
                dir_buf.as_mut_ptr().cast::<libc::c_void>(),
                dir_buf.len(),
            )
        };
        assert_eq!(dir_n, ACL_CONSUMER_XATTR_LEN as isize);
        assert_eq!(&dir_buf[..ACL_CONSUMER_XATTR_LEN], &expected_dir_acl);

        let st = fstat_linux(dir_fd.as_raw_fd()).expect("fstat dir");
        assert_eq!(st.st_mode & 0o007, 0);
        assert_eq!((st.st_mode >> 3) & 0o7, u32::from(ACL_PERM_RWX));
        assert_eq!((st.st_mode >> 6) & 0o7, u32::from(ACL_PERM_RWX));
        assert_eq!(st.st_uid, current_euid());

        // `chmod 0700` clobbers the ACL mask; re-granting restores it.
        fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        let st_clobbered = fstat_linux(dir_fd.as_raw_fd()).expect("fstat clobbered dir");
        assert_eq!((st_clobbered.st_mode >> 3) & 0o7, 0);

        grant_consumer_access(AccessTarget::Dir(&dir_fd), other_uid).expect("re-grant dir ACL");
        let st_restored = fstat_linux(dir_fd.as_raw_fd()).expect("fstat restored dir");
        assert_eq!(st_restored.st_mode & 0o007, 0);
        assert_eq!((st_restored.st_mode >> 3) & 0o7, u32::from(ACL_PERM_RWX));
        assert_eq!(st_restored.st_uid, current_euid());

        // 2. Regular file grant, read-back, and mode class bits.
        let file_path = dir_path.join("gen-00000000000000000001.shm");
        let (file, _id) = create_new_private_file(&file_path, 4096).expect("create file");
        grant_consumer_access(AccessTarget::File(&file), other_uid).expect("grant file ACL");

        let expected_file_acl = encode_consumer_acl(ACL_PERM_RW, other_uid).expect("encode file");
        let mut file_buf = [0u8; ACL_CONSUMER_XATTR_LEN + 64];
        // SAFETY: `file` is open, `POSIX_ACL_ACCESS_XATTR` is NUL-terminated, `file_buf` is valid.
        let file_n = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                POSIX_ACL_ACCESS_XATTR.as_ptr(),
                file_buf.as_mut_ptr().cast::<libc::c_void>(),
                file_buf.len(),
            )
        };
        assert_eq!(file_n, ACL_CONSUMER_XATTR_LEN as isize);
        assert_eq!(&file_buf[..ACL_CONSUMER_XATTR_LEN], &expected_file_acl);

        let file_st = fstat_linux(file.as_raw_fd()).expect("fstat file");
        assert_eq!(file_st.st_mode & 0o007, 0);
        assert_eq!((file_st.st_mode >> 3) & 0o7, u32::from(ACL_PERM_RW));
        assert_eq!((file_st.st_mode >> 6) & 0o7, u32::from(ACL_PERM_RW));
        assert_eq!(file_st.st_uid, current_euid());

        // 3. Unix socket grant, read-back, and mode class bits.
        let _listener = UnixListener::bind(&td.sock_path).expect("bind socket");
        fs::set_permissions(&td.sock_path, fs::Permissions::from_mode(0o600)).expect("chmod sock");
        grant_consumer_access(AccessTarget::Socket(&td.sock_path), other_uid)
            .expect("grant socket ACL");

        let c_sock = CString::new(td.sock_path.as_os_str().as_bytes()).expect("c_sock");
        let mut sock_buf = [0u8; ACL_CONSUMER_XATTR_LEN + 64];
        // SAFETY: `c_sock` and `POSIX_ACL_ACCESS_XATTR` are NUL-terminated; `sock_buf` is valid.
        let sock_n = unsafe {
            libc::lgetxattr(
                c_sock.as_ptr(),
                POSIX_ACL_ACCESS_XATTR.as_ptr(),
                sock_buf.as_mut_ptr().cast::<libc::c_void>(),
                sock_buf.len(),
            )
        };
        assert_eq!(sock_n, ACL_CONSUMER_XATTR_LEN as isize);
        assert_eq!(&sock_buf[..ACL_CONSUMER_XATTR_LEN], &expected_file_acl);

        let sock_st = lstat_linux(&c_sock).expect("lstat socket");
        assert_eq!(sock_st.st_mode & 0o007, 0);
        assert_eq!((sock_st.st_mode >> 3) & 0o7, u32::from(ACL_PERM_RW));
        assert_eq!((sock_st.st_mode >> 6) & 0o7, u32::from(ACL_PERM_RW));
        assert_eq!(sock_st.st_uid, current_euid());
    }
}
