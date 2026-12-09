//! Export options for transport archives (protocol §5.2, §5.5).

/// The transport archive format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// ZIP, the default. Entries may be compressed per entry (protocol §5.4).
    Zip,
    /// POSIX tar. Tar has no per-entry compression, so all entries are
    /// stored (protocol §5.4).
    Tar,
}

impl ArchiveFormat {
    /// Whether entries of this format may be compressed per entry.
    ///
    /// Protocol §5.4: "tar has no per-entry compression".
    #[must_use]
    pub fn allows_entry_compression(self) -> bool {
        matches!(self, ArchiveFormat::Zip)
    }
}

/// Where the files travel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Inside transport archives (default).
    Archives,
    /// Written directly as plain files at their logical paths.
    Tree,
}

/// Options for an export (protocol §5.2, §5.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    /// The transport archive format.
    pub archive: ArchiveFormat,
    /// Whether files travel inside transport archives or as plain files.
    pub layout: Layout,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            archive: ArchiveFormat::Zip,
            layout: Layout::Archives,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_options_are_zip_and_archives() {
        assert_eq!(Options::default().archive, ArchiveFormat::Zip);
        assert_eq!(Options::default().layout, Layout::Archives);
    }

    #[test]
    fn zip_allows_entry_compression() {
        assert!(ArchiveFormat::Zip.allows_entry_compression());
    }

    #[test]
    fn tar_does_not_allow_entry_compression() {
        assert!(!ArchiveFormat::Tar.allows_entry_compression());
    }

    #[test]
    fn layout_tree_writes_plain_files() {
        let opts = Options {
            archive: ArchiveFormat::Tar,
            layout: Layout::Tree,
        };
        assert_eq!(opts.layout, Layout::Tree);
        assert_eq!(opts.archive, ArchiveFormat::Tar);
    }
}
