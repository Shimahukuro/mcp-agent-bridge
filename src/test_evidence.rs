//! Private evidence from synthetic fixtures only.
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub(crate) fn preserve(root: &Path, evidence: &Path, files: &[&str]) -> io::Result<PathBuf> {
    let name = root.file_name().expect("fixture directory name");
    let staging = evidence.join(format!(
        ".{}.partial-{}",
        name.to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    let mut directories = DirBuilder::new();
    directories.mode(0o700).create(&staging)?;
    directories.recursive(true);
    for relative in files {
        let source = root.join(relative);
        match source.symlink_metadata() {
            Ok(metadata) if metadata.is_file() => {
                let destination = staging.join(relative);
                directories.create(destination.parent().expect("evidence parent"))?;
                io::copy(&mut File::open(source)?, &mut private_file(&destination)?)?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    private_file(&staging.join("COPY-NOTICE.txt"))?
        .write_all(b"Raw fixture files. SQLite transactional consistency is unverified.\n")?;
    let published = evidence.join(name);
    fs::rename(&staging, &published)?;
    Ok(published)
}

pub(crate) fn private_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}
