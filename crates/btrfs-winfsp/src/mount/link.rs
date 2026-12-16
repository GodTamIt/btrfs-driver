use btrfs_driver::{Error, InodeId, Kind};
use windows::Win32::Foundation::{
    STATUS_BUFFER_TOO_SMALL, STATUS_NOT_A_REPARSE_POINT, STATUS_REPARSE_POINT_NOT_RESOLVED,
};
use winfsp::{Result, constants::FSP_FSCTL_TRANSACT_PATH_SIZEMAX};

use super::{Btrfs, IO_REPARSE_TAG_SYMLINK, status, visible};

const MAX_LINKS: usize = 32;
const SYMLINK_FLAG_RELATIVE: u32 = 1;

/// A validated, volume-confined target, relative to the actual containing directory.
#[derive(Clone)]
pub(super) struct Link {
    target: String,
    /// True only when the final referent is a directory.
    pub(super) directory: bool,
    root: bool,
}

/// Expand a chain before returning any reparse data. Lexically cancelling
/// `alias/..` before looking up `alias` could select a different directory.
#[derive(Default)]
struct Target {
    parents: usize,
    names: Vec<String>,
    pending: Vec<String>,
}

impl Target {
    /// Prepends the next target to the unresolved suffix. An absolute target
    /// restarts at the selected volume root, never the host's drive root.
    fn expand(&mut self, bytes: &[u8], root: Option<&str>, depth: usize) -> Result<bool> {
        let path = str::from_utf8(bytes).map_err(|_| STATUS_REPARSE_POINT_NOT_RESOLVED)?;
        if path.is_empty() || path.starts_with("//") {
            return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
        }
        let absolute = path.starts_with('/');
        // A trailing separator requires a directory, just like a final `/.`.
        if path.ends_with('/') {
            self.pending.push(".".into());
        }
        self.prepend(path)?;
        if absolute {
            let root = root.ok_or(STATUS_REPARSE_POINT_NOT_RESOLVED)?;
            self.prepend(root)?;
            self.parents = depth;
            self.names.clear();
        }
        Ok(absolute)
    }

    fn prepend(&mut self, path: &str) -> Result<()> {
        if path.encode_utf16().count() * 2 >= FSP_FSCTL_TRANSACT_PATH_SIZEMAX {
            return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
        }
        for name in path.rsplit('/').filter(|name| !name.is_empty()) {
            if !matches!(name, "." | "..") && (!visible(name) || name.len() > 255) {
                return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
            }
            self.pending.push(name.to_owned());
        }
        Ok(())
    }

    fn ascend(&mut self) {
        if self.names.pop().is_none() {
            self.parents += 1;
        }
    }

    fn finish(self, directory: bool, root: bool) -> Result<Link> {
        let mut target = std::iter::repeat_n("..", self.parents)
            .chain(self.names.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\\");
        if target.is_empty() {
            target.push('.');
        }
        if target.encode_utf16().count() * 2 >= FSP_FSCTL_TRANSACT_PATH_SIZEMAX {
            return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
        }
        Ok(Link {
            target,
            directory,
            root,
        })
    }
}

impl Btrfs {
    /// `depth` counts real directories between the selected root and `parent`.
    /// A missing target is a file link; an unsafe target is not exposed.
    pub(super) async fn link(&self, id: InodeId, parent: InodeId, depth: usize) -> Result<Link> {
        self.expand_link(id, parent, depth, None).await
    }

    /// Test a proposed target against the same resolver used for reads. A
    /// path back through the placeholder would be a cycle after conversion.
    pub(super) async fn expand_link(
        &self,
        id: InodeId,
        parent: InodeId,
        depth: usize,
        mut proposed: Option<Vec<u8>>,
    ) -> Result<Link> {
        let mut target = Target::default();
        let creating = proposed.is_some();
        let mut current = Some(parent);
        let mut link = id;
        let root = self.volume.root();
        for _ in 0..MAX_LINKS {
            let bytes = if let Some(bytes) = proposed.take() {
                bytes
            } else {
                match self.volume.read_link(link).await {
                    Err(Error::Unsupported) => return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into()),
                    result => result.map_err(status)?,
                }
            };
            if target.expand(&bytes, self.symlink_root.as_deref(), depth)? {
                current = Some(root);
            }
            loop {
                let Some(name) = target.pending.pop() else {
                    return target.finish(current.is_some(), current == Some(root));
                };
                if let Some(dir) = current {
                    if let Some(mappings) = &self.mappings {
                        mappings.check_link_search(&self.volume, dir).await?;
                    } else if matches!(name.as_str(), "." | "..") {
                        self.volume.check_search(dir).await.map_err(status)?;
                    }
                }
                match name.as_str() {
                    "." => continue,
                    ".." => {
                        let dir = current.ok_or(STATUS_REPARSE_POINT_NOT_RESOLVED)?;
                        if dir != root {
                            current = Some(self.volume.lookup(dir, b"..").await.map_err(status)?);
                            target.ascend();
                        } else if creating {
                            return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
                        }
                        continue;
                    }
                    _ => (),
                }
                let Some(dir) = current else {
                    target.names.push(name);
                    continue;
                };
                let resolved = if let Some(dirs) = &self.folded {
                    let index = self.case_index(dirs, dir).await?;
                    index
                        .find(&name)
                        .map_err(|_| STATUS_REPARSE_POINT_NOT_RESOLVED)?
                        .map(|(id, _)| id)
                        .ok_or(Error::NotFound)
                } else {
                    self.volume.lookup(dir, name.as_bytes()).await
                };
                let child = match resolved {
                    Err(Error::NotFound) => {
                        current = None;
                        target.names.push(name);
                        continue;
                    }
                    result => result.map_err(status)?,
                };
                if child == id {
                    return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
                }
                match self.volume.metadata(child).await.map_err(status)?.kind {
                    Kind::Symlink => {
                        link = child;
                        break;
                    }
                    Kind::Directory => current = Some(child),
                    Kind::File if target.pending.is_empty() => current = None,
                    Kind::File | Kind::Special(_) => {
                        return Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into());
                    }
                }
                target.names.push(name);
            }
        }
        Err(STATUS_REPARSE_POINT_NOT_RESOLVED.into())
    }
}

impl Link {
    /// WinFsp consumes `.` and `..` during resolution. At the root that can
    /// leave an empty final path, so give its resolver the device-relative `\`.
    /// FSCTL_GET_REPARSE_POINT always gets a normal relative Windows name.
    pub(super) fn write(
        link: Option<&Self>,
        final_component: bool,
        buffer: &mut [u8],
    ) -> Result<u64> {
        let link = link.ok_or(STATUS_NOT_A_REPARSE_POINT)?;
        let path = if final_component && link.root {
            "\\"
        } else {
            &link.target
        };
        let length = path.encode_utf16().count() * 2;
        let data = buffer
            .get_mut(..20 + length)
            .ok_or(STATUS_BUFFER_TOO_SMALL)?;
        // REPARSE_DATA_BUFFER: substitute and print names share one UTF-16 range.
        data[..20].fill(0);
        data[..4].copy_from_slice(&IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        data[4..6].copy_from_slice(&((12 + length) as u16).to_le_bytes());
        data[10..12].copy_from_slice(&(length as u16).to_le_bytes());
        data[14..16].copy_from_slice(&(length as u16).to_le_bytes());
        data[16..20].copy_from_slice(&SYMLINK_FLAG_RELATIVE.to_le_bytes());
        let (units, _) = data[20..].as_chunks_mut::<2>();
        for (out, unit) in units.iter_mut().zip(path.encode_utf16()) {
            *out = unit.to_le_bytes();
        }
        Ok(data.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_targets_never_reach_the_windows_resolver() {
        for name in [
            "",
            "//host/share",
            "C:/windows",
            "C:relative",
            r"\\?\C:\file",
            r"a\b",
            "ok/CON.txt",
            "dir/aux /file",
            "com¹",
            "a:stream",
            "a./b",
            "a/../bad?",
        ] {
            assert!(
                Target::default()
                    .expand(name.as_bytes(), Some("/"), 1)
                    .is_err(),
                "{name}"
            );
        }
        assert!(Target::default().expand(&[255], None, 0).is_err());
        assert!(Target::default().expand(b"/etc", None, 0).is_err());
    }

    #[test]
    fn absolute_redirect_resets_the_base_but_keeps_the_suffix() {
        let mut target = Target::default();
        target.expand(b"alias/child", None, 1).unwrap();
        assert_eq!(target.pending.pop().as_deref(), Some("alias"));
        assert!(target.expand(b"/dir", Some("/prefix"), 1).unwrap());
        assert_eq!(target.parents, 1);
        assert_eq!(target.pending, ["child", "dir", "prefix"]);
    }

    #[test]
    fn the_root_is_relative_on_a_handle_and_device_relative_only_for_resolution() {
        let root = Target::default().finish(true, true).unwrap();
        let mut buffer = [0; 22];
        for (final_component, expected) in [(false, b'.'), (true, b'\\')] {
            assert_eq!(
                Link::write(Some(&root), final_component, &mut buffer).unwrap(),
                22
            );
            assert_eq!(&buffer[16..], &[1, 0, 0, 0, expected, 0]);
        }
    }

    #[test]
    fn relative_reparse_names_use_byte_lengths_and_no_nul_terminator() {
        let link = Link {
            target: "🌲".into(),
            directory: false,
            root: false,
        };
        let mut buffer = [0xaa; 24];
        assert!(Link::write(Some(&link), false, &mut buffer[..23]).is_err());
        assert_eq!(Link::write(Some(&link), false, &mut buffer).unwrap(), 24);
        assert_eq!(&buffer[..4], &IO_REPARSE_TAG_SYMLINK.to_le_bytes());
        assert_eq!(
            &buffer[4..20],
            &[16, 0, 0, 0, 0, 0, 4, 0, 0, 0, 4, 0, 1, 0, 0, 0]
        );
        assert_eq!(&buffer[20..], &[0x3c, 0xd8, 0x32, 0xdf]);
    }
}
