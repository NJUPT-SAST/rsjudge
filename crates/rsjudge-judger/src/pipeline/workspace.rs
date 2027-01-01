// SPDX-License-Identifier: Apache-2.0

//! The directory one submission is compiled and run in.
//!
//! The first slice keeps the directory under the system temporary directory,
//! which the runner grants to the sandbox dynamically. The per-run layout,
//! ownership and mount namespace of #548 will replace this type without
//! changing its callers.

use std::io;
use std::path::{Path, PathBuf};

use async_tempfile::{TempDir, TempFile};
use tokio::fs::write;
use tokio::io::AsyncWriteExt as _;

/// A run directory, removed when the last handle to it drops.
#[derive(Debug)]
pub struct Workspace {
    /// The owned temporary directory.
    dir: TempDir,
}

impl Workspace {
    /// Create an empty run directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be created.
    pub async fn create() -> io::Result<Self> {
        let dir = TempDir::builder()
            .prefix("rsjudge-run-")
            .create()
            .await
            .map_err(tempfile_error)?;

        Ok(Self { dir })
    }

    /// The path of the directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.dir_path()
    }

    /// The path of `name` inside the directory.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        self.dir.dir_path().join(name)
    }

    /// Write `contents` to `name` inside the directory and report its path.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be written.
    pub async fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> io::Result<PathBuf> {
        let path = self.join(name);
        write(&path, contents).await?;

        Ok(path)
    }

    /// Write `contents` to a freshly named file in the directory and report
    /// its path.
    ///
    /// The file uses the naming template `prefix` plus a random name and the
    /// optional `extension` suffix, so concurrent runs do not share a
    /// predictable source path.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be created or written.
    pub async fn write_with_template(
        &self,
        prefix: &str,
        extension: Option<&str>,
        contents: impl AsRef<[u8]>,
    ) -> io::Result<PathBuf> {
        let file = self.template_file(prefix, extension).await?;
        let path = file.file_path().clone();
        let mut file = file;
        file.write_all(contents.as_ref()).await?;
        file.flush().await?;
        let _ = file.keep();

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
    pub async fn random_path(&self, prefix: &str, extension: Option<&str>) -> io::Result<PathBuf> {
        let file = self.template_file(prefix, extension).await?;
        let path = file.file_path().clone();
        file.drop_async().await;

        Ok(path)
    }

    /// Create a named temporary file inside the directory.
    async fn template_file(&self, prefix: &str, extension: Option<&str>) -> io::Result<TempFile> {
        let suffix = extension.map(|extension| format!(".{extension}"));
        let mut builder = TempFile::builder();
        builder = builder.prefix(prefix).dir(self.dir.dir_path());
        if let Some(suffix) = suffix.as_deref() {
            builder = builder.suffix(suffix);
        }
        builder.create().await.map_err(tempfile_error)
    }

    /// Remove the directory asynchronously.
    pub async fn cleanup(self) {
        self.dir.drop_async().await;
    }
}

/// Convert an `async-tempfile` error into the `io::Error` the workspace
/// reports.
fn tempfile_error(error: async_tempfile::Error) -> io::Error {
    match error {
        async_tempfile::Error::Io(source) => source,
        other => io::Error::other(other),
    }
}

#[cfg(test)]
mod tests {
    use tokio::fs::read_to_string;

    use super::Workspace;

    #[tokio::test]
    async fn random_names_keep_the_extension() {
        let workspace = Workspace::create()
            .await
            .expect("failed to create the workspace");
        let path = workspace
            .write_with_template("src-", Some("c"), "int main(void) { return 0; }")
            .await
            .expect("failed to write the source");
        assert!(path.starts_with(workspace.path()));
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("c"));
        assert_eq!(
            read_to_string(&path)
                .await
                .expect("failed to read the source"),
            "int main(void) { return 0; }"
        );

        let out = workspace
            .random_path("out-", Some("jar"))
            .await
            .expect("failed to reserve the artifact path");
        assert_eq!(out.extension().and_then(|ext| ext.to_str()), Some("jar"));
        assert!(!out.exists(), "the placeholder was left behind");
    }

    #[tokio::test]
    async fn writes_files_inside_the_directory() {
        let workspace = Workspace::create()
            .await
            .expect("failed to create the workspace");
        let path = workspace
            .write("source.c", "int main(void) { return 0; }")
            .await
            .expect("failed to write the source");

        assert!(path.starts_with(workspace.path()));
        assert_eq!(
            read_to_string(&path)
                .await
                .expect("failed to read the source"),
            "int main(void) { return 0; }"
        );
        assert_eq!(workspace.join("source.c"), path);
    }
}
