//! A native revision is visible only as a complete directory. After an exclusive
//! rename the winning inode belongs to the catalog, even if a later sync fails.

use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use super::{Alloc, NativeSelection, SelfCompileError, TargetKind, next_stage_seq};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Winner {
    Ours,
    Existing,
}

/// One private stage per publisher. Only the producer that created it can remove it.
trait Stage {
    type Error;
    fn write_synced(&mut self, index: usize) -> Result<(), Self::Error>;
    fn sync_stage(&mut self) -> Result<(), Self::Error>;
    fn install_exclusive(&mut self) -> Result<Winner, Self::Error>;
    fn discard_stage(&mut self) -> Result<(), Self::Error>;
    fn sync_catalog(&mut self) -> Result<(), Self::Error>;
    fn check_winner(&mut self) -> Result<(), Self::Error>;
}

fn install<S: Stage>(stage: &mut S, count: usize) -> Result<(), S::Error> {
    let winner = (|| {
        for index in 0..count {
            stage.write_synced(index)?;
        }
        stage.sync_stage()?;
        stage.install_exclusive()
    })();
    if !matches!(winner, Ok(Winner::Ours)) {
        stage.discard_stage()?;
    }
    winner?;
    // A publisher can lose the rename before the winner has synced the catalog.
    // It must finish that sync itself and still check the exact artifact claim.
    stage.sync_catalog()?;
    stage.check_winner()
}

struct Directory<'a> {
    store: &'a Path,
    scope: &'static str,
    catalog: &'a Path,
    stage: &'a Path,
    files: &'a [(&'static str, &'a [u8], u32)],
    selected: NativeSelection,
    alloc: Alloc<'static>,
}

impl Directory<'_> {
    fn failed(&self, op: &str, error: std::io::Error) -> SelfCompileError {
        SelfCompileError::StoreError(std::format!("{op} native {} {}: {error}", self.scope, self.selected.key().text()))
    }

    fn sync(&self, dir: &Path, op: &str) -> Result<(), SelfCompileError> {
        File::open(dir).and_then(|file| file.sync_all()).map_err(|error| self.failed(op, error))
    }
}

impl Stage for Directory<'_> {
    type Error = SelfCompileError;

    fn write_synced(&mut self, index: usize) -> Result<(), SelfCompileError> {
        let (name, bytes, mode) = self.files[index];
        let mut file = File::create_new(self.stage.join(name)).map_err(|e| self.failed(name, e))?;
        file.write_all(bytes).map_err(|e| self.failed(name, e))?;
        file.set_permissions(fs::Permissions::from_mode(mode)).map_err(|e| self.failed(name, e))?;
        file.sync_all().map_err(|e| self.failed(name, e))
    }

    fn sync_stage(&mut self) -> Result<(), SelfCompileError> {
        self.sync(self.stage, "syncing stage for")
    }

    fn install_exclusive(&mut self) -> Result<Winner, SelfCompileError> {
        use blaze_sys::posix::{io::CWD, proc::{RenameFlags, rename_at_ex}};

        let syscall = |error: blaze_sys::Errno| self.failed("installing", std::io::Error::from_raw_os_error(i32::from(error.raw())));
        let mut src = [0u8; 4096];
        let mut dst = [0u8; 4096];
        let destination = self.catalog.join(self.selected.key().text());
        let from = blaze_sys::Path::in_buffer(self.stage.as_os_str().as_encoded_bytes(), &mut src).map_err(syscall)?;
        let to = blaze_sys::Path::in_buffer(destination.as_os_str().as_encoded_bytes(), &mut dst).map_err(syscall)?;
        match rename_at_ex(CWD, from, CWD, to, RenameFlags::EXCL) {
            Ok(()) => Ok(Winner::Ours),
            Err(blaze_sys::Errno::Exist) => Ok(Winner::Existing),
            Err(error) => Err(syscall(error)),
        }
    }

    fn discard_stage(&mut self) -> Result<(), SelfCompileError> {
        fs::remove_dir_all(self.stage).map_err(|e| self.failed("removing our unused stage for", e))
    }

    fn sync_catalog(&mut self) -> Result<(), SelfCompileError> {
        self.sync(self.catalog, "syncing catalog for")
    }

    fn check_winner(&mut self) -> Result<(), SelfCompileError> {
        blaze_proc_macro::native_lookup::check_selected(self.store, self.selected, self.alloc).map_err(|error| {
            SelfCompileError::StoreError(std::format!(
                "NativeModulePublicationConflict for {} {}: {error}", self.scope, self.selected.key().text()
            ))
        })
    }
}

pub(super) fn publish(
    store: &Path, selected: NativeSelection, files: &[(&'static str, &[u8], u32)], alloc: Alloc<'static>,
) -> Result<(), SelfCompileError> {
    let scope = match selected.kind() {
        TargetKind::BuildScript => "build-script",
        TargetKind::ProcMacro => "proc-macro",
    };
    let root = store.join(scope);
    let catalog = root.join("modules");
    let staging = root.join(".stage");
    let stage = staging.join(std::format!("{}.{}.{}", selected.key().text(), std::process::id(), next_stage_seq()));
    let mut dir = Directory { store, scope, catalog: &catalog, stage: &stage, files, selected, alloc };
    fs::create_dir_all(&catalog).map_err(|e| dir.failed("creating module catalog for", e))?;
    fs::create_dir_all(&staging).map_err(|e| dir.failed("creating staging area for", e))?;
    // First use may have created both the scope and its catalog. Persist their names too.
    dir.sync(&root, "syncing module directories for")?;
    dir.sync(store, "syncing module store for")?;
    // A previous process may have died with the same PID. Never adopt its stage.
    fs::create_dir(&stage).map_err(|e| dir.failed("creating private stage for", e))?;
    install(&mut dir, files.len())
}

#[cfg(test)]
mod tests;
