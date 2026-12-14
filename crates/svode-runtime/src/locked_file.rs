use std::{fs::File, ops::Deref};

/// An acquired exclusive file lock.
/// On Unix a child between fork and exec can inherit the file description.
/// Explicitly unlock instead of depending on closing the parent descriptor.
pub(crate) struct LockedFile {
    file: File,
    locked: bool,
}

impl LockedFile {
    pub(crate) fn new(file: File) -> Self {
        Self { file, locked: true }
    }

    pub(crate) fn release(mut self) -> Result<(), std::io::Error> {
        self.file.unlock()?;
        self.locked = false;
        Ok(())
    }
}

impl Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        if self.locked {
            let _ = self.file.unlock();
        }
    }
}
