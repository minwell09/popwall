use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("file is not a .gif: {0}")]
    NotAGif(PathBuf),
    #[error("wallpaper not found: {0}")]
    NotFound(String),
}

#[derive(Debug, Clone)]
pub struct LibraryEntry {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct WallpaperLibrary {
    root: PathBuf,
}

impl WallpaperLibrary {
    pub fn default_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("popwall")
            .join("wallpapers")
    }

    pub fn open_default() -> Result<Self, LibraryError> {
        Self::open(Self::default_dir())
    }

    pub fn open(root: PathBuf) -> Result<Self, LibraryError> {
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn list(&self) -> Result<Vec<LibraryEntry>, LibraryError> {
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.root)? {
            let item = item?;
            let path = item.path();
            if path.is_file() && is_gif_path(&path) {
                let size_bytes = item.metadata().map(|m| m.len()).unwrap_or(0);
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("unknown.gif")
                    .to_string();
                entries.push(LibraryEntry {
                    name,
                    path,
                    size_bytes,
                });
            }
        }
        entries.sort_by_key(|a| a.name.to_lowercase());
        Ok(entries)
    }

    pub fn import(&self, src: &Path) -> Result<LibraryEntry, LibraryError> {
        if !src.exists() {
            return Err(LibraryError::NotFound(src.display().to_string()));
        }
        if !is_gif_path(src) {
            return Err(LibraryError::NotAGif(src.to_path_buf()));
        }
        let file_name = src
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| LibraryError::NotFound(src.display().to_string()))?;

        let dest = self.root.join(file_name);
        if dest != src {
            fs::copy(src, &dest)?;
        }
        let size_bytes = fs::metadata(&dest)?.len();
        Ok(LibraryEntry {
            name: file_name.to_string(),
            path: dest,
            size_bytes,
        })
    }

    pub fn remove(&self, name: &str) -> Result<(), LibraryError> {
        let target = self.resolve(name)?;
        fs::remove_file(target)?;
        Ok(())
    }

    /// Resolve a user input that may be a direct file path or a library entry name (with or without `.gif`).
    pub fn resolve(&self, query: &str) -> Result<PathBuf, LibraryError> {
        let direct = PathBuf::from(query);
        if direct.exists() && direct.is_file() {
            return Ok(fs::canonicalize(direct)?);
        }

        let candidate = self.root.join(query);
        if candidate.exists() && candidate.is_file() {
            return Ok(candidate);
        }

        let with_ext = self.root.join(format!("{query}.gif"));
        if with_ext.exists() && with_ext.is_file() {
            return Ok(with_ext);
        }

        Err(LibraryError::NotFound(query.to_string()))
    }
}

pub fn is_gif_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("gif"))
        .unwrap_or(false)
}
