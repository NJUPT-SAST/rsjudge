// SPDX-License-Identifier: Apache-2.0

//! The directory one submission is compiled and run in.
//!
//! The first slice keeps the directory under the system temporary directory,
//! which the runner grants to the sandbox dynamically. The per-run layout,
//! ownership and mount namespace of #548 will replace this type without
//! changing its callers.

use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// A run directory, removed when the last handle to it drops.
#[derive(Debug)]
pub struct Workspace {
    /// The owned temporary directory.
    dir: tempfile::TempDir,
}

impl Workspace {
    /// Create an empty run directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be created.
    pub fn create() -> io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("rsjudge-run-")
            .tempdir()
            .map_err(io::Error::other)?;

        Ok(Self { dir })
    }

    /// The path of the directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The path of `name` inside the directory.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Write `contents` to `name` inside the directory and report its path.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be written.
    pub fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> io::Result<PathBuf> {
        let path = self.join(name);
        std::fs::write(&path, contents)?;

        Ok(path)
    }

    /// Write `contents` to a freshly named file in the directory and report
    /// its path.
    ///
    /// The name is random, so concurrent runs do not share a predictable
    /// source path; `extension` is kept as the suffix when one is given.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be created or written.
    pub fn write_random(
        &self,
        prefix: &str,
        extension: Option<&str>,
        contents: impl AsRef<[u8]>,
    ) -> io::Result<PathBuf> {
        let mut file = self.random_file(prefix, extension)?;
        file.write_all(contents.as_ref())?;
        let (_, path) = file.keep().map_err(|err| io::Error::other(err.error))?;

        Ok(path)
    }

    /// A free path for a file the caller will create, with a random name.
    ///
    /// The placeholder file is removed before the path is returned, so a
    /// compiler that fails to produce the artifact is still noticed.
    ///
    /// # Errors
    ///
    /// Returns an error when the placeholder cannot be created.
    pub fn random_path(&self, prefix: &str, extension: Option<&str>) -> io::Result<PathBuf> {
        let file = self.random_file(prefix, extension)?;
        let path = file.path().to_path_buf();

        Ok(path)
    }

    /// Create a named temporary file inside the directory.
    fn random_file(
        &self,
        prefix: &str,
        extension: Option<&str>,
    ) -> io::Result<tempfile::NamedTempFile> {
        let suffix = extension.map(|extension| format!(".{extension}"));
        let mut builder = tempfile::Builder::new();
        builder.prefix(prefix);
        if let Some(suffix) = suffix.as_deref() {
            builder.suffix(suffix);
        }
        builder
            .tempfile_in(self.dir.path())
            .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::Workspace;

    #[test]
    fn random_names_keep_the_extension() {
        let workspace = Workspace::create().expect("failed to create the workspace");
        let path = workspace
            .write_random("src-", Some("c"), "int main(void) { return 0; }")
            .expect("failed to write the source");
        assert!(path.starts_with(workspace.path()));
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("c"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("failed to read the source"),
            "int main(void) { return 0; }"
        );

        let out = workspace
            .random_path("out-", Some("jar"))
            .expect("failed to reserve the artifact path");
        assert_eq!(out.extension().and_then(|ext| ext.to_str()), Some("jar"));
        assert!(!out.exists(), "the placeholder was left behind");
    }

    #[test]
    fn writes_files_inside_the_directory() {
        let workspace = Workspace::create().expect("failed to create the workspace");
        let path = workspace
            .write("source.c", "int main(void) { return 0; }")
            .expect("failed to write the source");

        assert!(path.starts_with(workspace.path()));
        assert_eq!(
            std::fs::read_to_string(&path).expect("failed to read the source"),
            "int main(void) { return 0; }"
        );
        assert_eq!(workspace.join("source.c"), path);
    }
}
