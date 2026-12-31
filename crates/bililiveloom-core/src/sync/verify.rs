//! Bind automation files to the version selected at admission. Only a
//! user-selected, fixed directory may expand into a tree during planning.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Seek, SeekFrom},
    time::SystemTime,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Source {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    cover: Option<[u8; 32]>,
}

pub(crate) type Sources = BTreeMap<PathBuf, Source>;

fn open_regular(path: &Path) -> Result<File, String> {
    if !path.is_absolute() {
        return Err("自动化同步需要绝对文件路径".into());
    }
    crate::flows::assets::checked_file(path.parent().ok_or("同步源路径无效")?, path)
}

impl Source {
    pub(crate) fn capture(path: &Path, cover: bool) -> Result<Self, String> {
        let file = open_regular(path)?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let digest = if cover {
            let mut bytes = Vec::new();
            file.take(20 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 != meta.len() || bytes.len() > 20 * 1024 * 1024 {
                return Err("直播封面无效或已变化".into());
            }
            Some(crate::flows::assets::cover_digest(&bytes))
        } else {
            None
        };
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().map_err(|e| e.to_string())?,
            created: meta.created().ok(),
            cover: digest,
        })
    }

    pub(super) fn verify(&self, f: &File) -> Result<(), String> {
        let meta = f.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file()
            || self.len != meta.len()
            || meta.modified().ok() != Some(self.modified)
            || self.created != meta.created().ok()
        {
            return Err("自动化同步源文件已变化，请检查后重新运行".into());
        }
        Ok(())
    }

    pub(super) fn open(&self, path: &Path) -> Result<File, String> {
        let mut file = open_regular(path)?;
        self.verify(&file)?;
        if let Some(digest) = self.cover {
            if self.len > 20 * 1024 * 1024 {
                return Err("直播封面过大".into());
            }
            let mut bytes = Vec::with_capacity(self.len as usize);
            (&mut file)
                .take(self.len + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() as u64 != self.len
                || crate::flows::assets::cover_digest(&bytes) != digest
                || crate::flows::assets::validate_cover(&bytes).is_none()
            {
                return Err("直播封面无效或已变化".into());
            }
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queued_source_cannot_expand_or_change_between_planning_and_copy() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file.flv");
        fs::write(&file, b"first").unwrap();
        let spec = SyncSpec {
            source: file.display().to_string(),
            additional_sources: vec![],
            retry_skip_sources: vec![],
            directory_target: true,
            destination: dir.join("out").display().to_string(),
            recursive: true,
            conflict: SyncConflict::Skip,
        };
        let guards = Sources::from([(file.clone(), Source::capture(&file, false).unwrap())]);
        let plan = plan_guarded(&spec, 10, guards.clone()).unwrap();
        fs::write(&file, b"changed").unwrap();
        assert!(execute_plan(&plan, 10, &CancelToken::new(), |_, _| {}, |_| {}).is_err());
        fs::rename(&file, dir.join("old")).unwrap();
        fs::create_dir(&file).unwrap();
        fs::write(file.join("other"), b"unrelated").unwrap();
        assert!(plan_guarded(&spec, 10, guards).is_err());
        assert!(!dir.join("out/file.flv").exists());
    }
}
