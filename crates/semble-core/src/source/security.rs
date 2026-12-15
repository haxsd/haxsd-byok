//! Canonical path validation that keeps indexing inside an allowed source root.

use std::{
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
};

use crate::{Error, Result};

pub fn canonical_source_root(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        return Err(Error::SourceMissing(path.to_path_buf()));
    }
    if !path.is_dir() {
        return Err(Error::SourceNotDirectory(path.to_path_buf()));
    }
    path.canonicalize().map_err(|error| Error::io(path, error))
}

/// 在已知根目录内读源文件。
///
/// 发现阶段已经过滤过一次大小与类型，但发现到读取之间文件名、符号链接、挂载点都可能
/// 变；索引器读到的内容必须是“根目录内的普通文件且不超过上限”，否则一个被换成链接的
/// 文件就能把仓外内容（如 `~/.ssh/id_rsa`）嵌进索引。
#[derive(Clone, Copy)]
pub(crate) struct SourceReader<'a> {
    /// 已规范化的源根：所有读入路径都必须落在它下面。
    pub root: &'a Path,
    pub max_bytes: u64,
}

impl SourceReader<'_> {
    pub(crate) fn read(&self, relative: &Path) -> Result<Vec<u8>> {
        if relative.components().any(|component| {
            matches!(
                component,
                Component::ParentDir
                    | Component::RootDir
                    | Component::Prefix(_)
                    | Component::CurDir
            )
        }) {
            return Err(Error::UnsafePath(relative.to_path_buf()));
        }
        let joined = self.root.join(relative);
        let canonical = joined
            .canonicalize()
            .map_err(|error| Error::io(&joined, error))?;
        if !canonical.starts_with(self.root) {
            return Err(Error::UnsafePath(relative.to_path_buf()));
        }
        // 只开一次、只 `stat` 一次（Unix 上是 `fstat`）：`canonicalize` 之后的路径不再需要与
        // 一个更早的元数据对账，打开的就是校检过的那个链接目标。
        let mut file = File::open(&canonical).map_err(|error| Error::io(&canonical, error))?;
        let opened = file
            .metadata()
            .map_err(|error| Error::io(&canonical, error))?;
        if !opened.is_file() {
            return Err(Error::UnsafePath(relative.to_path_buf()));
        }
        // 打开后先按元数据卡一道：超限文件不必白读一整个上限进内存再丢掉。
        if opened.len() > self.max_bytes {
            return Err(Error::InvalidRequest(format!(
                "source file {} exceeds the {} byte limit",
                relative.display(),
                self.max_bytes
            )));
        }
        let mut buffer = Vec::new();
        file.by_ref()
            .take(self.max_bytes.saturating_add(1))
            .read_to_end(&mut buffer)
            .map_err(|error| Error::io(&canonical, error))?;
        // 元数据与读取之间也可能增长，所以以实际读到的长度为准。
        if buffer.len() as u64 > self.max_bytes {
            return Err(Error::InvalidRequest(format!(
                "source file {} exceeds the {} byte limit",
                relative.display(),
                self.max_bytes
            )));
        }
        Ok(buffer)
    }

    pub(crate) fn text(self, relative: &str) -> Result<String> {
        let bytes = self.read(Path::new(relative))?;
        Ok(match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, content).expect("write");
    }

    #[test]
    fn reads_a_file_inside_the_root() {
        let directory = tempfile::tempdir().expect("tempdir");
        write(&directory.path().join("src/lib.rs"), "pub fn ok() {}");
        let root = canonical_source_root(directory.path()).expect("root");
        let reader = SourceReader {
            root: &root,
            max_bytes: 1024,
        };
        assert_eq!(
            String::from_utf8_lossy(&reader.read(Path::new("src/lib.rs")).expect("read")),
            "pub fn ok() {}"
        );
    }

    #[test]
    fn rejects_traversal_absolute_paths_and_symlink_escapes() {
        let directory = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        write(&outside.path().join("secret.txt"), "secret");
        let root = canonical_source_root(directory.path()).expect("root");
        let reader = SourceReader {
            root: &root,
            max_bytes: 1024,
        };
        assert!(matches!(
            reader.read(Path::new("../secret.txt")),
            Err(Error::UnsafePath(_))
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path().join("secret.txt"), root.join("linked.txt"))
                .expect("symlink");
            assert!(matches!(
                reader.read(Path::new("linked.txt")),
                Err(Error::UnsafePath(_))
            ));
        }
    }

    #[test]
    fn rejects_files_over_the_byte_limit() {
        let directory = tempfile::tempdir().expect("tempdir");
        write(&directory.path().join("big.txt"), "0123456789");
        let root = canonical_source_root(directory.path()).expect("root");
        let reader = SourceReader {
            root: &root,
            max_bytes: 5,
        };
        // 超限不是路径不安全：文件在根目录内也是普通文件，只是太大——报成越界会让用户
        // 在“路径怎么不安全了”上面白找一圈。
        assert!(matches!(
            reader.read(Path::new("big.txt")),
            Err(Error::InvalidRequest(_))
        ));
    }
}
