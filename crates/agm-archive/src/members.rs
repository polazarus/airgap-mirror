//! Tar members with every extension entry bounded (R92, R93).
//!
//! The `tar` crate, iterating normally, reads a GNU long-name or long-link
//! entry and a PAX header whole into memory, as large as its header says,
//! and never yields it: a few MB of gzip can make it allocate gigabytes.
//! [`members`] reads the archive raw instead, refuses an extension entry
//! over [`MAX_EXTENSION`] before reading it, and gives each member its path
//! as GNU tar and POSIX write it: a PAX `path`, else a GNU long name, else
//! the header's name (and ustar prefix).
//!
//! A PAX `size` is refused: raw reading does not apply it, and `agm` reads
//! no file of 8 GiB or more from a tar, the size a header itself holds.

use std::io::{self, Read};

/// The largest extension entry read: a path is at most a few KiB.
pub const MAX_EXTENSION: u64 = 64 * 1024;

/// One member of a tar: its path, long names applied, and its entry.
pub struct Member<'a, R: 'a + Read> {
    /// The path as the archive gives it, with no leading or trailing
    /// processing beyond a GNU long name's final NULs.
    pub path: Vec<u8>,
    /// The entry, its header and its data.
    pub entry: tar::Entry<'a, R>,
}

/// The members of a tar, in order: see the module.
pub struct Members<'a, R: 'a + Read> {
    entries: tar::Entries<'a, R>,
}

/// The members of `archive`, every extension entry bounded.
///
/// # Errors
/// As [`tar::Archive::entries`]: when the archive was read already.
pub fn members<R: Read>(archive: &mut tar::Archive<R>) -> io::Result<Members<'_, R>> {
    Ok(Members {
        entries: archive.entries()?.raw(true),
    })
}

impl<'a, R: Read> Iterator for Members<'a, R> {
    type Item = io::Result<Member<'a, R>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.read().transpose()
    }
}

impl<'a, R: Read> Members<'a, R> {
    fn read(&mut self) -> io::Result<Option<Member<'a, R>>> {
        let mut long_name: Option<Vec<u8>> = None;
        let mut pax_path: Option<Vec<u8>> = None;
        let mut pending = false;
        loop {
            let Some(entry) = self.entries.next().transpose()? else {
                return if pending {
                    Err(invalid("an extension entry with no member after it"))
                } else {
                    Ok(None)
                };
            };
            let kind = entry.header().entry_type();
            if kind.is_gnu_longname() {
                let mut name = extension(entry)?;
                while name.last() == Some(&0) {
                    name.pop();
                }
                if long_name.replace(name).is_some() {
                    return Err(invalid("two long names for one member"));
                }
                pending = true;
            } else if kind.is_gnu_longlink() {
                extension(entry)?;
                pending = true;
            } else if kind.is_pax_local_extensions() {
                let bytes = extension(entry)?;
                for record in tar::PaxExtensions::new(&bytes) {
                    let record = record.map_err(|_| invalid("a PAX record that is not one"))?;
                    match record.key_bytes() {
                        b"path" => pax_path = Some(record.value_bytes().to_vec()),
                        b"size" => return Err(invalid("a PAX size, which agm does not read")),
                        _ => {}
                    }
                }
                pending = true;
            } else if kind.is_pax_global_extensions() {
                extension(entry)?;
            } else {
                let path = match pax_path.or(long_name) {
                    Some(path) => path,
                    None => entry.header().path_bytes().into_owned(),
                };
                return Ok(Some(Member { path, entry }));
            }
        }
    }
}

/// A reader that fails once more than `limit` bytes are asked of it,
/// where [`Read::take`] would end quietly: a tar cut at a block boundary
/// reads as a whole, shorter archive.
pub struct Capped<R> {
    inner: R,
    left: u64,
}

/// `inner`, failing past `limit` bytes with [`io::ErrorKind::InvalidData`].
pub fn capped<R: Read>(inner: R, limit: u64) -> Capped<R> {
    Capped { inner, left: limit }
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            // One byte more tells a stream that ends here from one that
            // goes on.
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(invalid("more bytes than the limit")),
            };
        }
        let wanted = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let read = self.inner.read(&mut buf[..wanted])?;
        self.left -= read as u64;
        Ok(read)
    }
}

/// The bytes of an extension entry, refused over [`MAX_EXTENSION`] before
/// any is read.
fn extension<R: Read>(mut entry: tar::Entry<'_, R>) -> io::Result<Vec<u8>> {
    let size = entry.header().entry_size()?;
    if size > MAX_EXTENSION {
        return Err(invalid(&format!(
            "an extension entry of {size} bytes, over {MAX_EXTENSION}"
        )));
    }
    let mut bytes = Vec::new();
    (&mut entry).take(MAX_EXTENSION).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::{MAX_EXTENSION, members};

    /// A tar of `files` (path, bytes) as `tar::Builder` writes them: GNU
    /// headers, so a path over 100 bytes takes a long-name entry.
    fn gnu(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, bytes) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            builder.append_data(&mut header, path, *bytes).unwrap();
        }
        builder.into_inner().unwrap()
    }

    /// One raw block of `kind` with `size` in its header and `body`.
    fn block(kind: u8, name: &str, size: u64, body: &[u8]) -> Vec<u8> {
        let mut header = tar::Header::new_ustar();
        header.set_path(name).unwrap();
        header.set_size(size);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_cksum();
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend_from_slice(body);
        bytes.resize(bytes.len().div_ceil(512) * 512, 0);
        bytes
    }

    /// A PAX record, `<length> <key>=<value>\n`, its length counting
    /// its own digits.
    fn pax_record(key: &str, value: &str) -> String {
        let rest = format!(" {key}={value}\n");
        let mut length = rest.len() + 1;
        while length.to_string().len() + rest.len() != length {
            length = length.to_string().len() + rest.len();
        }
        format!("{length}{rest}")
    }

    fn read_all(tar: &[u8]) -> std::io::Result<Vec<(String, Vec<u8>)>> {
        let mut archive = tar::Archive::new(tar);
        let mut found = Vec::new();
        for member in members(&mut archive)? {
            let mut member = member?;
            let mut bytes = Vec::new();
            member.entry.read_to_end(&mut bytes)?;
            found.push((String::from_utf8(member.path).unwrap(), bytes));
        }
        Ok(found)
    }

    #[test]
    fn a_capped_reader_fails_past_its_limit_and_not_at_it() {
        let mut bytes = Vec::new();
        super::capped(&b"abcd"[..], 4)
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"abcd");
        let error = super::capped(&b"abcde"[..], 4)
            .read_to_end(&mut Vec::new())
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_gnu_long_name_is_the_members_path() {
        let long = format!(
            "volume-extracted/files/3f/{}-serde-1.0.210.crate",
            "a".repeat(120)
        );
        let tar = gnu(&[("short", b"one"), (&long, b"two")]);
        assert_eq!(
            read_all(&tar).unwrap(),
            [
                ("short".to_string(), b"one".to_vec()),
                (long, b"two".to_vec())
            ]
        );
    }

    #[test]
    fn a_pax_path_is_the_members_path() {
        let long = format!("x/{}", "b".repeat(150));
        let record = pax_record("path", &long);
        let mut tar = block(b'x', "PaxHeaders/x", record.len() as u64, record.as_bytes());
        tar.extend(block(b'0', "x/short", 3, b"one"));
        tar.extend([0; 1024]);
        assert_eq!(read_all(&tar).unwrap(), [(long, b"one".to_vec())]);
    }

    #[test]
    fn an_extension_entry_over_the_bound_is_refused_unread() {
        // The header claims 8 GiB; the archive holds no such bytes, and
        // nothing is read or allocated for them.
        for kind in *b"LKxg" {
            let mut tar = block(kind, "././@LongLink", 8 << 30, b"");
            tar.extend([0; 1024]);
            let error = read_all(&tar).unwrap_err();
            assert!(
                error.to_string().contains(&format!("over {MAX_EXTENSION}")),
                "{error}"
            );
        }
    }

    #[test]
    fn a_pax_size_or_a_dangling_extension_is_refused() {
        let record = pax_record("size", "100");
        let mut tar = block(b'x', "PaxHeaders/x", record.len() as u64, record.as_bytes());
        tar.extend(block(b'0', "x", 3, b"one"));
        tar.extend([0; 1024]);
        assert!(read_all(&tar).unwrap_err().to_string().contains("PAX size"));
        let mut tar = block(b'L', "././@LongLink", 4, b"name");
        tar.extend([0; 1024]);
        assert!(
            read_all(&tar)
                .unwrap_err()
                .to_string()
                .contains("no member")
        );
    }
}
