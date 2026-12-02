use crate::torrserver::config::Directories;
use crate::torrserver::network::{official_client, official_request};
use crate::torrserver::release::{
    archive_executable_name, AssetTarget, OfficialKind, SelectedAsset, MAX_RELEASE_ASSET_SIZE,
};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;
use zip::ZipArchive;

const MAX_EXECUTABLE_SIZE: usize = 256 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 4096;

impl SelectedAsset {
    pub fn is_zip(&self) -> bool {
        self.name.ends_with(".zip")
    }
}

fn expected_machine(target: AssetTarget) -> Option<u16> {
    match target.arch {
        "amd64" => Some(0x8664),
        "386" => Some(0x014c),
        "arm64" => Some(0xaa64),
        _ => None,
    }
}

pub fn validate_pe_header(bytes: &[u8], target: AssetTarget) -> Result<(), String> {
    if bytes.len() < 64 || bytes.get(..2) != Some(b"MZ") {
        return Err("Загруженный файл не является Windows EXE".to_string());
    }
    let offset = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    let header_end = offset
        .checked_add(24)
        .ok_or_else(|| "Повреждён заголовок Windows EXE".to_string())?;
    if header_end > bytes.len() || bytes.get(offset..offset + 4) != Some(b"PE\0\0") {
        return Err("Повреждён заголовок Windows EXE".to_string());
    }
    if let Some(expected) = expected_machine(target) {
        let actual = u16::from_le_bytes([bytes[offset + 4], bytes[offset + 5]]);
        if actual != expected {
            return Err("Архитектура загруженного EXE не совпадает с системой".to_string());
        }
    }
    Ok(())
}

pub fn validate_pe_file(path: &Path, target: AssetTarget) -> Result<(), String> {
    let metadata = std::fs::metadata(path)
        .map_err(|_| "Не удалось проверить загруженный TorrServer".to_string())?;
    if metadata.len() < 64 || metadata.len() > MAX_EXECUTABLE_SIZE as u64 {
        return Err("Некорректный размер загруженного TorrServer".to_string());
    }
    let mut file =
        File::open(path).map_err(|_| "Не удалось проверить загруженный TorrServer".to_string())?;
    let mut header = vec![0_u8; 4096];
    let read = file
        .read(&mut header)
        .map_err(|_| "Не удалось проверить загруженный TorrServer".to_string())?;
    validate_pe_header(&header[..read], target)
}

fn validate_archive_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 1024
        || name.contains('\\')
        || name.contains('\0')
        || name.starts_with('/')
        || name.as_bytes().get(1) == Some(&b':')
    {
        return Err("В архиве TorrServer обнаружен небезопасный путь".to_string());
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return Err("В архиве TorrServer обнаружен абсолютный путь".to_string());
    }
    for component in path.components() {
        if !matches!(component, Component::Normal(_) | Component::CurDir) {
            return Err("В архиве TorrServer обнаружен обход каталога".to_string());
        }
    }
    Ok(())
}

/// Only the expected executable is copied out of the ZIP. No archive path is
/// ever joined to a filesystem path, and reading the complete entry makes the
/// zip crate verify its CRC.
pub fn extract_zip_executable(
    archive_path: &Path,
    destination_dir: &Path,
    asset_name: &str,
) -> Result<NamedTempFile, String> {
    let metadata = std::fs::metadata(archive_path)
        .map_err(|_| "Не удалось открыть архив TorrServer".to_string())?;
    if metadata.len() > MAX_RELEASE_ASSET_SIZE {
        return Err("Архив TorrServer превышает допустимый размер".to_string());
    }
    let file =
        File::open(archive_path).map_err(|_| "Не удалось открыть архив TorrServer".to_string())?;
    let mut archive =
        ZipArchive::new(file).map_err(|_| "Повреждён архив TorrServer".to_string())?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err("В архиве TorrServer слишком много файлов".to_string());
    }
    let expected = archive_executable_name(asset_name)?;
    let mut selected = None;
    let mut selected_size = 0_u64;
    let mut total_size = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|_| "Повреждён архив TorrServer".to_string())?;
        validate_archive_name(entry.name())?;
        if entry.encrypted() || entry.is_symlink() {
            return Err("В архиве TorrServer есть зашифрованные файлы или ссылки".to_string());
        }
        total_size = total_size
            .checked_add(entry.size())
            .filter(|size| *size <= MAX_RELEASE_ASSET_SIZE)
            .ok_or_else(|| "Архив TorrServer слишком велик после распаковки".to_string())?;
        if entry.is_dir() {
            continue;
        }
        let matches = entry.enclosed_name().is_some_and(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case(&expected)
                        || name.eq_ignore_ascii_case("torrserver.exe")
                })
        });
        if matches {
            if selected.is_some() {
                return Err("В архиве TorrServer несколько исполняемых файлов".to_string());
            }
            if entry.size() > MAX_EXECUTABLE_SIZE as u64 {
                return Err("Исполняемый файл в архиве слишком велик".to_string());
            }
            selected = Some(index);
            selected_size = entry.size();
        }
    }
    let index = selected.ok_or_else(|| "В архиве TorrServer нет нужного EXE".to_string())?;
    let mut output = NamedTempFile::new_in(destination_dir)
        .map_err(|_| "Не удалось создать временный файл TorrServer".to_string())?;
    let entry = archive
        .by_index(index)
        .map_err(|_| "Повреждён архив TorrServer".to_string())?;
    let copied = io::copy(&mut entry.take(MAX_EXECUTABLE_SIZE as u64 + 1), &mut output)
        .map_err(|_| "Не удалось распаковать TorrServer или нарушена CRC".to_string())?;
    if copied > MAX_EXECUTABLE_SIZE as u64 || copied != selected_size {
        return Err("Некорректный размер исполняемого файла TorrServer".to_string());
    }
    output
        .flush()
        .and_then(|_| output.as_file().sync_all())
        .map_err(|_| "Не удалось записать распакованный TorrServer".to_string())?;
    Ok(output)
}

pub fn atomic_replace(temp: NamedTempFile, target: &Path) -> Result<(), String> {
    temp.persist(target)
        .map_err(|_| "Не удалось атомарно заменить TorrServer".to_string())?;
    Ok(())
}

fn remove_link(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(original) => {
            // Windows represents directory links/junctions so that remove_dir
            // removes the link itself. Never recurse through the link target.
            #[cfg(windows)]
            if std::fs::remove_dir(path).is_ok() {
                return Ok(());
            }
            Err(original)
        }
    }
}

/// Idempotent uninstall of files owned by this domain. A missing executable,
/// data directory or root is already-clean state, not a reason to retain stale
/// installation settings. Unknown files keep the root non-empty and untouched.
pub fn remove_installation_files(
    directories: &Directories,
    keep_data: bool,
) -> Result<Vec<String>, String> {
    if !directories.root_is_safe()? {
        return Ok(Vec::new());
    }
    let mut removed = Vec::new();
    match std::fs::symlink_metadata(&directories.executable) {
        Ok(metadata) if metadata.file_type().is_file() || metadata.file_type().is_symlink() => {
            remove_link(&directories.executable)
                .map_err(|_| "Не удалось удалить TorrServer".to_string())?;
            removed.push(directories.executable.to_string_lossy().into_owned());
        }
        Ok(_) => return Err("Небезопасный исполняемый файл TorrServer".to_string()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("Не удалось проверить TorrServer перед удалением".to_string()),
    }

    if !keep_data && directories.data_dir_is_safe()? {
        match std::fs::symlink_metadata(&directories.data) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                remove_link(&directories.data)
                    .map_err(|_| "Не удалось удалить ссылку на данные TorrServer".to_string())?;
                removed.push(directories.data.to_string_lossy().into_owned());
            }
            Ok(metadata) if metadata.file_type().is_dir() => {
                std::fs::remove_dir_all(&directories.data)
                    .map_err(|_| "Не удалось удалить данные TorrServer".to_string())?;
                removed.push(directories.data.to_string_lossy().into_owned());
            }
            Ok(_) => return Err("Небезопасный каталог данных TorrServer".to_string()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("Не удалось проверить данные TorrServer".to_string()),
        }
    }

    match directories.root_is_safe()? {
        false => return Ok(removed),
        true => {}
    }
    match std::fs::read_dir(&directories.root) {
        Ok(entries) => {
            if entries.into_iter().next().is_none() {
                std::fs::remove_dir(&directories.root)
                    .map_err(|_| "Не удалось удалить пустой каталог TorrServer".to_string())?;
                removed.push(directories.root.to_string_lossy().into_owned());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("Не удалось проверить каталог TorrServer".to_string()),
    }
    Ok(removed)
}

pub async fn download_and_install(
    asset: SelectedAsset,
    directories: &Directories,
    target: AssetTarget,
) -> Result<PathBuf, String> {
    directories.ensure()?;
    let maximum = asset.size.unwrap_or(MAX_RELEASE_ASSET_SIZE);
    if maximum == 0 || maximum > MAX_RELEASE_ASSET_SIZE {
        return Err("Некорректный размер файла релиза".to_string());
    }
    let client = official_client(true)?;
    let mut response = official_request(&client, asset.url.clone(), OfficialKind::Download).await?;
    if response
        .content_length()
        .is_some_and(|length| length > maximum)
    {
        return Err("Файл релиза TorrServer превышает заявленный размер".to_string());
    }
    let mut temp = NamedTempFile::new_in(&directories.root)
        .map_err(|_| "Не удалось создать временный файл TorrServer".to_string())?;
    let mut downloaded = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Ошибка загрузки TorrServer".to_string())?
    {
        downloaded = downloaded
            .checked_add(chunk.len() as u64)
            .filter(|size| *size <= maximum)
            .ok_or_else(|| "Файл релиза TorrServer превышает допустимый размер".to_string())?;
        temp.write_all(&chunk)
            .map_err(|_| "Не удалось записать загруженный TorrServer".to_string())?;
    }
    if asset.size.is_some_and(|size| downloaded != size) {
        return Err("Размер загруженного TorrServer не совпадает с релизом".to_string());
    }
    temp.flush()
        .and_then(|_| temp.as_file().sync_all())
        .map_err(|_| "Не удалось завершить загрузку TorrServer".to_string())?;
    let archive_path = temp.path().to_path_buf();
    let is_zip = asset.is_zip();
    let expected_name = asset.name.clone();

    let mut validated = if is_zip {
        let root = directories.root.clone();
        let extracted = tokio::task::spawn_blocking(move || {
            extract_zip_executable(&archive_path, &root, &expected_name)
        })
        .await
        .map_err(|_| "Не удалось завершить проверку архива TorrServer".to_string())??;
        validate_pe_file(extracted.path(), target)?;
        drop(temp);
        extracted
    } else {
        validate_pe_file(temp.path(), target)?;
        temp
    };
    if !is_zip {
        // The PE check reads through a separate handle; sync the original
        // download before the same-volume atomic rename.
        validated
            .flush()
            .and_then(|_| validated.as_file().sync_all())
            .map_err(|_| "Не удалось завершить загрузку TorrServer".to_string())?;
    }
    atomic_replace(validated, &directories.executable)?;
    Ok(directories.executable.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::write::FileOptions;

    fn pe_fixture(machine: u16) -> Vec<u8> {
        let mut bytes = vec![0_u8; 512];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&128_u32.to_le_bytes());
        bytes[128..132].copy_from_slice(b"PE\0\0");
        bytes[132..134].copy_from_slice(&machine.to_le_bytes());
        bytes
    }

    fn write_zip(entries: &[(&str, Vec<u8>, Option<u32>)]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            for (name, data, mode) in entries {
                let mut options: FileOptions<'static, ()> = FileOptions::default();
                if let Some(mode) = mode {
                    options = options.unix_permissions(*mode);
                }
                writer.start_file(*name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        let mut bytes = cursor.into_inner();
        // zip 2's public permission setter deliberately discards file-type
        // bits. Patch central-directory attributes so the symlink fixture is a
        // real Unix symlink entry rather than an ordinary executable.
        let eocd = bytes.len() - 22;
        let central_offset =
            u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let mut offset = central_offset;
        for (_, _, mode) in entries {
            assert_eq!(&bytes[offset..offset + 4], b"PK\x01\x02");
            if let Some(mode) = mode {
                bytes[offset + 38..offset + 42]
                    .copy_from_slice(&((*mode << 16) as u32).to_le_bytes());
            }
            let name_len =
                u16::from_le_bytes(bytes[offset + 28..offset + 30].try_into().unwrap()) as usize;
            let extra_len =
                u16::from_le_bytes(bytes[offset + 30..offset + 32].try_into().unwrap()) as usize;
            let comment_len =
                u16::from_le_bytes(bytes[offset + 32..offset + 34].try_into().unwrap()) as usize;
            offset += 46 + name_len + extra_len + comment_len;
        }
        bytes
    }

    #[test]
    fn validates_pe_signature_offset_and_machine() {
        let target = AssetTarget::windows("amd64");
        validate_pe_header(&pe_fixture(0x8664), target).unwrap();
        assert!(validate_pe_header(&pe_fixture(0x014c), target).is_err());
        assert!(validate_pe_header(b"not an exe", target).is_err());
        let mut damaged = pe_fixture(0x8664);
        damaged[128] = b'X';
        assert!(validate_pe_header(&damaged, target).is_err());
    }

    #[test]
    fn zip_selects_only_the_expected_nested_executable() {
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("release.zip");
        let bytes = write_zip(&[
            ("README.txt", b"readme".to_vec(), None),
            ("bin/TorrServer-windows-amd64.exe", pe_fixture(0x8664), None),
        ]);
        std::fs::write(&archive_path, bytes).unwrap();
        let executable =
            extract_zip_executable(&archive_path, temp.path(), "TorrServer-windows-amd64.zip")
                .unwrap();
        validate_pe_header(
            &std::fs::read(executable.path()).unwrap(),
            AssetTarget::windows("amd64"),
        )
        .unwrap();
    }

    #[test]
    fn zip_rejects_traversal_absolute_backslash_and_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("release.zip");
        for (name, mode) in [
            ("../TorrServer-windows-amd64.exe", None),
            ("/TorrServer-windows-amd64.exe", None),
            ("C:/TorrServer-windows-amd64.exe", None),
            ("bin\\TorrServer-windows-amd64.exe", None),
            ("TorrServer-windows-amd64.exe", Some(0o120755)),
        ] {
            let bytes = write_zip(&[(name, pe_fixture(0x8664), mode)]);
            std::fs::write(&archive_path, bytes).unwrap();
            assert!(
                extract_zip_executable(&archive_path, temp.path(), "TorrServer-windows-amd64.zip",)
                    .is_err(),
                "accepted archive entry {name}"
            );
        }
    }

    #[test]
    fn zip_rejects_duplicate_or_missing_executables_and_crc_errors() {
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("release.zip");
        let duplicate = write_zip(&[
            ("a/TorrServer-windows-amd64.exe", pe_fixture(0x8664), None),
            ("b/torrserver.exe", pe_fixture(0x8664), None),
        ]);
        std::fs::write(&archive_path, duplicate).unwrap();
        assert!(
            extract_zip_executable(&archive_path, temp.path(), "TorrServer-windows-amd64.zip",)
                .is_err()
        );

        let missing = write_zip(&[("README.txt", b"readme".to_vec(), None)]);
        std::fs::write(&archive_path, missing).unwrap();
        assert!(
            extract_zip_executable(&archive_path, temp.path(), "TorrServer-windows-amd64.zip",)
                .is_err()
        );

        let mut corrupted =
            write_zip(&[("TorrServer-windows-amd64.exe", pe_fixture(0x8664), None)]);
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        std::fs::write(&archive_path, corrupted).unwrap();
        assert!(
            extract_zip_executable(&archive_path, temp.path(), "TorrServer-windows-amd64.zip",)
                .is_err()
        );
    }

    #[test]
    fn atomic_replace_switches_only_a_validated_temp_file() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("torrserver.exe");
        std::fs::write(&target, b"old").unwrap();
        let mut replacement = NamedTempFile::new_in(temp.path()).unwrap();
        replacement.write_all(b"new").unwrap();
        replacement.flush().unwrap();
        atomic_replace(replacement, &target).unwrap();
        assert_eq!(std::fs::read(target).unwrap(), b"new");
    }

    #[test]
    fn uninstall_is_idempotent_after_executable_or_data_was_already_removed() {
        let temp = tempfile::tempdir().unwrap();
        let directories = Directories::from_app_data(temp.path().to_path_buf());
        directories.ensure().unwrap();
        std::fs::write(&directories.executable, b"old").unwrap();
        std::fs::remove_dir_all(&directories.data).unwrap();

        let removed = remove_installation_files(&directories, false).unwrap();
        assert_eq!(removed.len(), 2); // executable and the now-empty root
        assert!(!directories.executable.exists());
        assert!(!directories.root.exists());
        assert!(remove_installation_files(&directories, false)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn uninstall_keep_data_preserves_the_data_directory() {
        let temp = tempfile::tempdir().unwrap();
        let directories = Directories::from_app_data(temp.path().to_path_buf());
        directories.ensure().unwrap();
        std::fs::write(&directories.executable, b"old").unwrap();
        std::fs::write(directories.data.join("state"), b"keep").unwrap();

        remove_installation_files(&directories, true).unwrap();
        assert!(!directories.executable.exists());
        assert_eq!(
            std::fs::read(directories.data.join("state")).unwrap(),
            b"keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_unlinks_data_without_touching_its_target() {
        let temp = tempfile::tempdir().unwrap();
        let directories = Directories::from_app_data(temp.path().to_path_buf());
        directories.ensure().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("state"), b"keep").unwrap();
        std::fs::remove_dir(&directories.data).unwrap();
        std::os::unix::fs::symlink(&outside, &directories.data).unwrap();

        remove_installation_files(&directories, false).unwrap();
        assert!(!directories.data.exists());
        assert_eq!(std::fs::read(outside.join("state")).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_refuses_a_symlinked_root() {
        let temp = tempfile::tempdir().unwrap();
        let app_data = temp.path().join("app");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&app_data).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let directories = Directories::from_app_data(app_data);
        std::fs::write(outside.join("torrserver"), b"keep").unwrap();
        std::fs::create_dir(outside.join("data")).unwrap();
        std::os::unix::fs::symlink(&outside, &directories.root).unwrap();

        assert!(remove_installation_files(&directories, false).is_err());
        assert_eq!(std::fs::read(outside.join("torrserver")).unwrap(), b"keep");
        assert!(outside.join("data").is_dir());
    }
}
