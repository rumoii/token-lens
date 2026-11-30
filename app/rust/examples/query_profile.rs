//! `query_profile --data <TEMP/ledger> --out <TEMP/results>`

#[path = "support/system_home.rs"]
mod system_home;

use rusqlite::{Connection, OpenFlags};
use rust_lib_token_lens::query_profile;
use std::{
    env, fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn path_key(path: &Path) -> String {
    let path = path.to_string_lossy();
    if cfg!(windows) {
        path.replace('/', "\\")
            .trim_start_matches("\\\\?\\")
            .to_lowercase()
    } else {
        path.into_owned()
    }
}

fn within(root: &Path, path: &Path) -> bool {
    let root = path_key(root);
    let path = path_key(path);
    path == root
        || path
            .strip_prefix(root.trim_end_matches(std::path::MAIN_SEPARATOR))
            .is_some_and(|suffix| suffix.starts_with(std::path::MAIN_SEPARATOR))
}

fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn checked_temp_path(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err("profile paths must be absolute and contain no '..' components".into());
    }
    let mut homes = vec![system_home::system_home()?];
    homes.extend(
        ["HOME", "USERPROFILE"]
            .into_iter()
            .filter_map(env::var_os)
            .map(PathBuf::from),
    );
    let protected = |path: &Path| {
        homes.iter().any(|home| {
            path_key(path) == path_key(home)
                || within(&home.join(".token-lens"), path)
                || within(&home.join("AppData/Roaming/Token Lens"), path)
                || within(&home.join("Library/Application Support/Token Lens"), path)
        }) || env::var_os("APPDATA")
            .is_some_and(|root| within(&PathBuf::from(root).join("Token Lens"), path))
    };
    if protected(path) {
        return Err("profile path points to a protected home or ledger".into());
    }
    let temp = env::temp_dir();
    let resolved_temp = temp.canonicalize()?;
    let root = [&temp, &resolved_temp]
        .into_iter()
        .find(|root| within(root, path) && path_key(root) != path_key(path))
        .ok_or("profile paths must be inside the system TEMP directory")?;
    let root_components = root.components().count();
    let mut resolved_path = resolved_temp;
    for part in path.components().skip(root_components) {
        let Component::Normal(name) = part else {
            return Err("profile path must contain only normal components below TEMP".into());
        };
        // Reject alternate data streams, aliases with trailing dots/spaces, and device paths.
        if cfg!(windows) {
            let name = name.to_string_lossy();
            if name.contains(':') || name.ends_with(['.', ' ']) {
                return Err("invalid Windows profile path component".into());
            }
        }
        resolved_path.push(name);
    }
    if protected(&resolved_path) {
        return Err("resolved profile path points to a protected ledger".into());
    }
    Ok(resolved_path)
}

fn check_ancestors(path: &Path, allow_missing: bool) -> Result<()> {
    let temp = env::temp_dir().canonicalize()?;
    let below_temp: Vec<_> = path
        .ancestors()
        .take_while(|ancestor| path_key(ancestor) != path_key(&temp))
        .collect();
    for ancestor in below_temp.into_iter().rev() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() && !linked(&metadata) => {}
            Ok(_) => return Err("profile directory paths must be ordinary directories".into()),
            Err(error) if allow_missing && error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn file_link_count(file: &fs::File) -> std::io::Result<u32> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct FileInformation {
        attributes: u32,
        times: [[u32; 2]; 3],
        volume_serial: u32,
        size: [u32; 2],
        links: u32,
        file_index: [u32; 2],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            handle: std::os::windows::io::RawHandle,
            out: *mut FileInformation,
        ) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<FileInformation>::uninit();
    // The handle is live and Windows initializes the structure on success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() }.links)
}

#[cfg(unix)]
fn file_link_count(file: &fs::File) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

fn copy_input(source: &Path, target: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if !metadata.is_file() || linked(&metadata) {
        return Err("profile inputs must be ordinary files without links".into());
    }
    let mut input = fs::File::open(source)?;
    if file_link_count(&input)? != 1 {
        return Err("profile input must have a single hard link".into());
    }
    let mut output = fs::File::create_new(target)?;
    std::io::copy(&mut input, &mut output)?;
    Ok(())
}

fn check_source_files(copy: &Path) -> Result<()> {
    // StatsClient::sources checks the existence of paths stored in active ledger rows.
    let db = Connection::open_with_flags(copy.join("ledger.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = db.prepare(
        "SELECT DISTINCT source_file FROM usage_records WHERE active=1 AND source_file IS NOT NULL",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let path = checked_temp_path(Path::new(&path))?;
        check_ancestors(path.parent().ok_or("source file has no parent")?, true)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) if linked(&metadata) => return Err("source file is a link".into()),
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn run(data: &Path, out: &Path) -> Result<()> {
    let data = checked_temp_path(data)?;
    let out = checked_temp_path(out)?;
    if within(&data, &out) || within(&out, &data) {
        return Err("profile input and output must not overlap".into());
    }
    check_ancestors(&data, false)?;
    check_ancestors(&out, true)?;
    fs::create_dir_all(&out)?;
    if fs::read_dir(&out)?.next().is_some() {
        return Err("profile output directory must be empty".into());
    }
    let copy = tempfile::tempdir_in(&out)?;
    // The supplying writer must be closed. Copy the WAL too if it still contains frames.
    for name in [
        "ledger.db",
        "ledger.db-wal",
        "price-catalog.json",
        "manual-prices.json",
    ] {
        let file = data.join(name);
        match fs::symlink_metadata(&file) {
            Err(error) if name != "ledger.db" && error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => copy_input(&file, &copy.path().join(name))?,
        }
    }
    check_source_files(copy.path())?;
    let report = query_profile(copy.path())?;
    copy.close()?;
    serde_json::to_writer_pretty(fs::File::create_new(out.join("profile.json"))?, &report)?;
    Ok(())
}

fn main() {
    let result = match env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        [data_flag, data, out_flag, out] if data_flag == "--data" && out_flag == "--out" => {
            run(Path::new(data), Path::new(out))
        }
        _ => Err("usage: query_profile --data <TEMP/ledger> --out <TEMP/results>".into()),
    };
    if let Err(error) = result {
        eprintln!("query_profile: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_real_ledger_and_directory_traversal() {
        let protected = system_home::system_home()
            .unwrap()
            .join("AppData/Roaming/Token Lens/Token Lens/data");
        assert!(checked_temp_path(&protected)
            .unwrap_err()
            .to_string()
            .contains("protected"));
        assert!(checked_temp_path(&std::env::temp_dir().join("sample/../data")).is_err());
    }

    #[test]
    fn refuses_a_hard_link_before_copying_ledger_bytes() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("input.db");
        let linked = root.path().join("linked.db");
        let output = root.path().join("copy.db");
        fs::write(&input, b"fixture").unwrap();
        fs::hard_link(&input, &linked).unwrap();
        assert!(copy_input(&linked, &output)
            .unwrap_err()
            .to_string()
            .contains("link"));
        assert!(!output.exists());
    }
}
