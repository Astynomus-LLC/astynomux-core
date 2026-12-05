use std::{
    ffi::c_void,
    fs::{self, File, OpenOptions},
    io,
    mem::size_of,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, Prefix},
    ptr::{addr_of_mut, null_mut},
};

use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_FILE_OBJECT,
        },
        *,
    },
    Storage::FileSystem::*,
    System::{
        SystemServices::{ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, IO_REPARSE_TAG_AF_UNIX},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

fn denied(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} must be private to the current user", path.display()),
    )
}

fn local(path: &Path) -> io::Result<()> {
    // Don't interpret a UNC/device namespace (e.g. \\.\pipe) as a socket directory.
    let absolute = std::path::absolute(path)?;
    match absolute.components().next() {
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
        {
            Ok(())
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a local drive path",
        )),
    }
}

struct Descriptor(*mut c_void);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: Both descriptor constructors used here return LocalAlloc memory.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn current_user_matches(sid: PSID, user: PSID) -> bool {
    // SYSTEM and machine administrators are trusted, as root is on Unix.
    // SAFETY: The SIDs borrow live, OS-generated security descriptors/token data.
    unsafe {
        EqualSid(sid, user) != 0
            || IsWellKnownSid(sid, WinLocalSystemSid) != 0
            || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
    }
}

fn check_acl(file: &File, path: &Path) -> io::Result<()> {
    let (mut owner, mut acl, mut desc) = (null_mut(), null_mut(), null_mut());
    // SAFETY: The file owns its handle; output slots live through the call. SIDs and
    // ACL borrow the descriptor allocation retained for this whole function.
    let error = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut desc,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let _desc = Descriptor(desc);
    if owner.is_null() || acl.is_null() {
        return Err(denied(path));
    }
    let mut token = null_mut();
    // SAFETY: Returns an owned process token; no impersonation or privilege adjustment.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // TokenUser contains a pointer followed by a variable SID in the same buffer.
    // Use pointer-aligned storage large enough for the largest possible SID.
    const WORDS: usize =
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>());
    let mut buf = [0usize; WORDS];
    let mut len = 0;
    // SAFETY: All pointers reference live, sufficiently sized/aligned storage.
    let user = unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid
    };
    if !current_user_matches(owner, user) {
        return Err(denied(path));
    }
    // Fail closed on unusual ACE types instead of accidentally ignoring an allow ACE.
    // SAFETY: GetAce returns pointers into this OS-validated ACL. Read the SID only
    // for a standard ACCESS_ALLOWED_ACE; it begins at the variable SidStart field.
    unsafe {
        for i in 0..u32::from((*acl).AceCount) {
            let mut ace = null_mut();
            if GetAce(acl, i, &mut ace) == 0 {
                return Err(io::Error::last_os_error());
            }
            match u32::from((*ace.cast::<ACE_HEADER>()).AceType) {
                ACCESS_DENIED_ACE_TYPE => continue,
                ACCESS_ALLOWED_ACE_TYPE => {
                    let sid = addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast();
                    if current_user_matches(sid, user)
                        || IsWellKnownSid(sid, WinCreatorOwnerRightsSid) != 0
                        || IsWellKnownSid(sid, WinCreatorOwnerSid) != 0
                    {
                        continue;
                    }
                }
                _ => {}
            }
            return Err(denied(path));
        }
    }
    Ok(())
}

fn open_checked(path: &Path, directory: bool) -> io::Result<File> {
    local(path)?;
    let file = OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: Kernel writes the selected fixed-size structure through its output pointer.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if directory {
        if tag.FileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)
            != FILE_ATTRIBUTE_DIRECTORY
        {
            return Err(denied(path));
        }
    } else if tag.ReparseTag != IO_REPARSE_TAG_AF_UNIX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an AF_UNIX socket",
        ));
    }
    check_acl(&file, path)?;
    Ok(file)
}

pub(crate) fn check_private_dir(path: &Path) -> io::Result<()> {
    open_checked(path, true).map(drop)
}

pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match check_private_dir(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match create_private_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => check_private_dir(path),
        Err(e) => Err(e),
    }
}

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    local(path)?;
    let mut desc = null_mut();
    // Protected DACL; only the owner has access; files and directories inherit it.
    // SAFETY: The literal is NUL-terminated UTF-16. The returned descriptor is retained
    // while CreateDirectoryW copies it. No window with an inherited permissive DACL.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            windows_sys::w!("D:P(A;OICI;FA;;;OW)"),
            SDDL_REVISION_1,
            &mut desc,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let desc = Descriptor(desc);
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: desc.0,
        bInheritHandle: 0,
    };
    let name: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe { CreateDirectoryW(name.as_ptr(), &attrs) } == 0 {
        return Err(io::Error::last_os_error());
    }
    check_private_dir(path)
}

pub(super) fn open_private_socket(path: &Path) -> io::Result<File> {
    open_checked(path, false)
}

pub(super) fn file_id(file: &File) -> io::Result<super::super::SocketId> {
    let mut id = FILE_ID_INFO::default();
    // SAFETY: The checked handle is open for attributes and the fixed-size
    // output structure lives through the kernel call.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((
        id.VolumeSerialNumber,
        u128::from_le_bytes(id.FileId.Identifier),
    ))
}

pub(crate) fn same_directory(a: &Path, b: &Path) -> io::Result<bool> {
    Ok(file_id(&open_checked(a, true)?)? == file_id(&open_checked(b, true)?)?)
}

pub(super) struct Endpoint(File);
impl Endpoint {
    pub(super) fn capture(path: &Path) -> io::Result<Self> {
        open_private_socket(path).map(Self)
    }

    pub(super) fn socket_id(&self) -> io::Result<super::super::SocketId> {
        file_id(&self.0)
    }
}

pub(super) fn unlink_by_handle(file: &File) -> io::Result<()> {
    // Reopen by *handle*. A replacement pathname is never deleted,
    // nor do we hold DELETE access that could block other clients' opens.
    // SAFETY: ReOpenFile borrows the live no-follow handle and returns a new one.
    let h = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            DELETE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_DELETE_ON_CLOSE,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    drop(unsafe { OwnedHandle::from_raw_handle(h) });
    Ok(())
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = unlink_by_handle(&self.0);
    }
}
