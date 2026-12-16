use std::collections::BTreeMap;

use btrfs_driver::Credentials;
use windows::{
    Win32::{
        Foundation::{HANDLE, HLOCAL, STATUS_ACCESS_DENIED},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_USER, TokenUser,
        },
    },
    core::{Owned, PWSTR},
};
use winfsp::{Result, constants::FspTransactKind, filesystem::FileSystemContext};

use super::{Btrfs, Mappings};

const EVERYONE: &str = "S-1-1-0";

impl Mappings {
    /// Grant every token exactly the declared Unix identity's rights.
    pub(in crate::mount) fn fixed(user: Credentials) -> Self {
        Self(BTreeMap::from([(EVERYONE.to_owned(), user)]))
    }
}

impl Btrfs {
    /// Use the requesting user, not the mount process, for ownership and for
    /// the second access check under the mutation lock. A rename without a
    /// caller token cannot authorize a move into a different directory.
    pub(in crate::mount) fn request_user(&self, rename: bool) -> Result<Option<Credentials>> {
        let Some(mappings) = self.mappings.as_ref().filter(|_| self.volume.is_writable()) else {
            return Ok(None);
        };
        if let Some(user) = mappings.0.get(EVERYONE) {
            return Ok(Some(user.clone()));
        }
        // SAFETY: Only synchronous Create, Open or Rename calls this. The
        // discriminants select the request arms. WinFsp owns the token;
        // FSP_FSCTL_TRANSACT_REQ_TOKEN_HANDLE selects its low 32 bits.
        #[allow(unsafe_code)]
        let sid = unsafe {
            self.with_operation_request(|request| {
                let token = if !rename
                    && request.Kind == FspTransactKind::FspFsctlTransactCreateKind as u32
                {
                    request.Req.Create.AccessToken
                } else if rename
                    && request.Kind == FspTransactKind::FspFsctlTransactSetInformationKind as u32
                {
                    let info = &request.Req.SetInformation;
                    match info.FileInformationClass {
                        10 => info.Info.Rename.AccessToken,
                        65 => info.Info.RenameEx.AccessToken,
                        _ => return None,
                    }
                } else {
                    return None;
                };
                let handle = HANDLE((token as u32 as usize) as *mut _);
                if handle.is_invalid() {
                    return None;
                }
                // TOKEN_USER plus SECURITY_MAX_SID_SIZE, aligned for a pointer.
                let mut data = [0usize; 32];
                GetTokenInformation(
                    handle,
                    TokenUser,
                    Some(data.as_mut_ptr().cast()),
                    size_of_val(&data) as u32,
                    &mut 0,
                )
                .ok()?;
                let user = &*data.as_ptr().cast::<TOKEN_USER>();
                let mut sid = PWSTR::null();
                ConvertSidToStringSidW(user.User.Sid, &mut sid).ok()?;
                let _owner = Owned::new(HLOCAL(sid.0.cast()));
                sid.to_string().ok()
            })
            .flatten()
        };
        let user = sid
            .and_then(|sid| mappings.0.get(&sid))
            .ok_or(STATUS_ACCESS_DENIED)?;
        Ok(Some(user.clone()))
    }
}
