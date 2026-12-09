use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tauri::State;

use crate::AppState;
use crate::runner;

/// 文件传输面板的一行（本地或远程）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpEntry {
    pub name: String,
    /// 绝对路径；前端直接拿它做下一次列举，不再自己拼分隔符。
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FtpListing {
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<FtpEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadSummary {
    pub uploaded: usize,
    pub skipped: usize,
    pub bytes: u64,
    pub destination: String,
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn entry_name(path: &str) -> Option<String> {
    path.rsplit(['/', '\\'])
        .next()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn modified_secs(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

fn sort_entries(entries: &mut [FtpEntry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn list_local_directory(path: &str) -> Result<FtpListing, String> {
    let root = PathBuf::from(path);
    let metadata = fs::metadata(&root).map_err(|error| format!("本地路径不可用: {error}"))?;
    if !metadata.is_dir() {
        return Err(format!("不是目录: {}", root.display()));
    }

    let mut entries = Vec::new();
    let read = fs::read_dir(&root).map_err(|error| format!("读取本地目录失败: {error}"))?;
    for entry in read {
        let entry = entry.map_err(|error| format!("读取本地目录项失败: {error}"))?;
        let full = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        // 跟随符号链接判断类型；坏链接按普通文件显示，不阻断整个列表。
        let metadata = fs::metadata(&full).ok();
        let is_dir = metadata
            .as_ref()
            .map(|value| value.is_dir())
            .unwrap_or(false);
        let size = metadata.as_ref().map(|value| value.len()).unwrap_or(0);
        let modified = metadata.as_ref().map(modified_secs).unwrap_or(0);
        entries.push(FtpEntry {
            name,
            path: full.to_string_lossy().to_string(),
            is_dir,
            size,
            modified,
        });
    }
    sort_entries(&mut entries);

    Ok(FtpListing {
        path: root.to_string_lossy().to_string(),
        parent: root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.to_string_lossy().to_string()),
        entries,
    })
}

/// 把相对路径解析到部署目录下；绝对路径原样使用。
fn resolve_remote_path(base: &str, path: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let path = path.trim();
    let joined = if path.is_empty() {
        if base.is_empty() {
            "/".to_string()
        } else {
            base.to_string()
        }
    } else if path.starts_with('/') {
        path.to_string()
    } else if base.is_empty() {
        format!("/{}", path.trim_start_matches('/'))
    } else {
        format!("{}/{}", base, path.trim_start_matches('/'))
    };

    let mut value = joined;
    while value.len() > 1 && value.ends_with('/') {
        value.pop();
    }
    if value.is_empty() {
        "/".to_string()
    } else {
        value
    }
}

fn remote_parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(index) => Some(trimmed[..index].to_string()),
        None => None,
    }
}

/// 解析 `find -printf '%y\t%s\t%T@\t%p\n'` 的输出。
fn parse_find_output(output: &str) -> Vec<FtpEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(kind), Some(size), Some(modified), Some(full)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let name = full.rsplit('/').next().unwrap_or(full);
        if name.is_empty() {
            continue;
        }
        entries.push(FtpEntry {
            name: name.to_string(),
            path: full.to_string(),
            is_dir: kind == "d",
            size: size.parse().unwrap_or(0),
            modified: modified
                .parse::<f64>()
                .map(|value| value as i64)
                .unwrap_or(0),
        });
    }
    sort_entries(&mut entries);
    entries
}

/// 解析 `find -printf '%s\t%P\n'` 的清单。
fn parse_size_manifest(output: &str) -> HashMap<String, u64> {
    let mut sizes = HashMap::new();
    for line in output.lines() {
        let Some((size, relative)) = line.split_once('\t') else {
            continue;
        };
        let Ok(size) = size.parse::<u64>() else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        sizes.insert(relative.to_string(), size);
    }
    sizes
}

fn hash_file(path: &Path) -> Result<String, String> {
    let mut file =
        fs::File::open(path).map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("读取 {} 失败: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn load_target(state: &State<'_, AppState>, deployment_id: &str) -> Result<runner::Target, String> {
    let connection = state
        .db
        .lock()
        .map_err(|error| format!("数据库连接被占用: {error}"))?;
    runner::load_target(&connection, deployment_id)
}

fn ensure_remote_dir(target: &runner::Target, path: &str) -> Result<(), String> {
    let script = format!("test -d {} && echo yes || echo no", shell_quote(path));
    let (success, output) =
        runner::capture_target_command(target, "sh", &["-lc".to_string(), script])?;
    if !success {
        return Err(format!("检查远程目录失败: {}", output.trim()));
    }
    if output.trim() != "yes" {
        return Err(format!("远程目录不存在: {path}"));
    }
    Ok(())
}

fn join_entry(root: &str, relative: &str, filesystem: bool) -> String {
    if filesystem {
        Path::new(root).join(relative).to_string_lossy().to_string()
    } else {
        format!("{}/{}", root.trim_end_matches('/'), relative)
    }
}

fn destination_base(target: &runner::Target, remote_dir: &str) -> Result<String, String> {
    if target.kind == "filesystem" {
        let directory = if remote_dir.trim().is_empty() {
            target.remote_path.clone()
        } else {
            remote_dir.trim().to_string()
        };
        if !Path::new(&directory).is_dir() {
            return Err(format!("目标目录不存在: {directory}"));
        }
        Ok(directory)
    } else {
        let directory = resolve_remote_path(&target.remote_path, remote_dir);
        ensure_remote_dir(target, &directory)?;
        Ok(directory)
    }
}

fn ensure_target_directory(target: &runner::Target, root: &str) -> Result<(), String> {
    if target.kind == "filesystem" {
        fs::create_dir_all(root).map_err(|error| format!("创建本地目录失败: {error}"))
    } else {
        runner::ensure_target_dir(target, root)
    }
}

/// 递归收集本地文件：相对路径（统一 `/` 分隔）、绝对路径、大小。
fn collect_local_files(root: &Path) -> Result<Vec<(String, PathBuf, u64)>, String> {
    let mut files = Vec::new();
    walk_local_files(root, root, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

fn walk_local_files(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf, u64)>,
) -> Result<(), String> {
    let read = fs::read_dir(directory)
        .map_err(|error| format!("读取本地目录 {} 失败: {error}", directory.display()))?;
    for entry in read {
        let entry = entry.map_err(|error| format!("读取本地目录项失败: {error}"))?;
        let full = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| format!("读取 {} 类型失败: {error}", full.display()))?;
        if file_type.is_dir() {
            walk_local_files(root, &full, files)?;
            continue;
        }
        // 目录符号链接不跟随，避免环；指向文件的链接按文件处理。
        if file_type.is_symlink() && !fs::metadata(&full).map(|m| m.is_file()).unwrap_or(false) {
            continue;
        }
        if !file_type.is_file() && !file_type.is_symlink() {
            continue;
        }
        let relative = full
            .strip_prefix(root)
            .map_err(|error| format!("计算相对路径失败: {error}"))?;
        let relative = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let size = fs::metadata(&full).map(|value| value.len()).unwrap_or(0);
        files.push((relative, full, size));
    }
    Ok(())
}

fn remote_file_sizes(target: &runner::Target, root: &str) -> Result<HashMap<String, u64>, String> {
    if target.kind == "filesystem" {
        return Ok(collect_local_files(Path::new(root))?
            .into_iter()
            .map(|(relative, _, size)| (relative, size))
            .collect());
    }

    let script = format!("find {} -type f -printf '%s\\t%P\\n'", shell_quote(root));
    let (success, stdout, stderr) =
        runner::capture_target_stdout(target, "sh", &["-lc".to_string(), script])?;
    if !success {
        return Err(format!("读取远程目录失败: {}", stderr.trim()));
    }
    Ok(parse_size_manifest(&String::from_utf8_lossy(&stdout)))
}

fn remote_hashes(
    target: &runner::Target,
    root: &str,
    relatives: &[String],
) -> Result<HashMap<String, String>, String> {
    let mut hashes = HashMap::new();
    if relatives.is_empty() {
        return Ok(hashes);
    }

    if target.kind == "filesystem" {
        for relative in relatives {
            let path = Path::new(root).join(relative);
            if let Ok(hash) = hash_file(&path) {
                hashes.insert(relative.clone(), hash);
            }
        }
        return Ok(hashes);
    }

    let root = root.trim_end_matches('/');
    // 一次 ssh 里算一批，避免每个文件建一次连接。
    for chunk in relatives.chunks(64) {
        let paths: Vec<String> = chunk
            .iter()
            .map(|relative| format!("{root}/{relative}"))
            .collect();
        let (success, output) = runner::capture_target_command(target, "sha256sum", &paths)?;
        if !success {
            return Err(format!("计算远程文件哈希失败: {}", output.trim()));
        }
        for line in output.lines() {
            if line.len() < 66 {
                continue;
            }
            let hash = &line[..64];
            let path = line[64..].trim_start_matches([' ', '*']);
            if let Some(relative) = path
                .strip_prefix(root)
                .and_then(|rest| rest.strip_prefix('/'))
            {
                hashes.insert(relative.to_string(), hash.to_string());
            }
        }
    }
    Ok(hashes)
}

fn ensure_upload_parents(
    target: &runner::Target,
    root: &str,
    relatives: &[String],
) -> Result<(), String> {
    let mut parents: Vec<String> = relatives
        .iter()
        .filter_map(|relative| {
            relative
                .rsplit_once('/')
                .map(|(parent, _)| join_entry(root, parent, target.kind == "filesystem"))
        })
        .collect();
    parents.sort();
    parents.dedup();

    if target.kind == "filesystem" {
        for parent in parents {
            fs::create_dir_all(&parent).map_err(|error| format!("创建本地目录失败: {error}"))?;
        }
        return Ok(());
    }

    for chunk in parents.chunks(50) {
        let mut args = vec!["-p".to_string()];
        args.extend(chunk.iter().cloned());
        let (success, output) = runner::capture_target_command(target, "mkdir", &args)?;
        if !success {
            return Err(format!("创建远程目录失败: {}", output.trim()));
        }
    }
    Ok(())
}

/// 上传一组文件到 `root`：同名同大小先比哈希，内容相同则跳过，否则覆盖。
fn upload_files(
    target: &runner::Target,
    root: &str,
    files: &[(String, PathBuf, u64)],
) -> Result<UploadSummary, String> {
    ensure_target_directory(target, root)?;
    let existing = remote_file_sizes(target, root)?;

    let candidates: Vec<&(String, PathBuf, u64)> = files
        .iter()
        .filter(|(relative, _, size)| existing.get(relative) == Some(size))
        .collect();

    let mut local_hashes = HashMap::new();
    for (relative, path, _) in &candidates {
        local_hashes.insert(relative.clone(), hash_file(path)?);
    }
    let candidate_relatives: Vec<String> = candidates
        .iter()
        .map(|(relative, _, _)| relative.clone())
        .collect();
    let remote_hashes = remote_hashes(target, root, &candidate_relatives)?;

    let mut changed = Vec::new();
    let mut skipped = 0;
    for file in files {
        if let Some(remote_hash) = remote_hashes.get(&file.0)
            && local_hashes.get(&file.0) == Some(remote_hash)
        {
            skipped += 1;
            continue;
        }
        changed.push(file);
    }

    let changed_relatives: Vec<String> = changed
        .iter()
        .map(|(relative, _, _)| relative.clone())
        .collect();
    ensure_upload_parents(target, root, &changed_relatives)?;

    let mut uploaded = 0;
    let mut bytes = 0;
    for (relative, path, size) in &changed {
        let destination = join_entry(root, relative, target.kind == "filesystem");
        runner::upload_to_target(target, path, &destination)?;
        uploaded += 1;
        bytes += size;
    }

    Ok(UploadSummary {
        uploaded,
        skipped,
        bytes,
        destination: root.to_string(),
    })
}

fn copy_local_entry(source: &Path, destination: &Path) -> Result<(), String> {
    let metadata =
        fs::metadata(source).map_err(|error| format!("读取 {} 失败: {error}", source.display()))?;
    if metadata.is_dir() {
        fs::create_dir_all(destination)
            .map_err(|error| format!("创建 {} 失败: {error}", destination.display()))?;
        for entry in fs::read_dir(source).map_err(|error| format!("读取目录失败: {error}"))? {
            let entry = entry.map_err(|error| format!("读取目录项失败: {error}"))?;
            copy_local_entry(&entry.path(), &destination.join(entry.file_name()))?;
        }
        return Ok(());
    }

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败: {error}", parent.display()))?;
    }
    fs::copy(source, destination)
        .map(|_| ())
        .map_err(|error| format!("复制 {} 失败: {error}", source.display()))
}

#[tauri::command(async)]
pub fn list_local_ftp_dir(path: String) -> Result<FtpListing, String> {
    list_local_directory(path.trim())
}

#[tauri::command(async)]
pub fn list_remote_ftp_dir(
    state: State<'_, AppState>,
    deployment_id: String,
    path: String,
) -> Result<FtpListing, String> {
    let target = load_target(&state, &deployment_id)?;
    if target.kind == "filesystem" {
        let directory = if path.trim().is_empty() {
            target.remote_path.clone()
        } else {
            path.trim().to_string()
        };
        return list_local_directory(&directory);
    }

    let directory = resolve_remote_path(&target.remote_path, &path);
    ensure_remote_dir(&target, &directory)?;
    let script = format!(
        "find {} -mindepth 1 -maxdepth 1 -printf '%y\\t%s\\t%T@\\t%p\\n'",
        shell_quote(&directory)
    );
    let (success, stdout, stderr) =
        runner::capture_target_stdout(&target, "sh", &["-lc".to_string(), script])?;
    let entries = parse_find_output(&String::from_utf8_lossy(&stdout));
    if !success && entries.is_empty() {
        return Err(format!("读取远程目录失败: {}", stderr.trim()));
    }

    Ok(FtpListing {
        path: directory.clone(),
        parent: remote_parent(&directory),
        entries,
    })
}

#[tauri::command(async)]
pub fn upload_ftp_entry(
    state: State<'_, AppState>,
    deployment_id: String,
    local_path: String,
    remote_dir: String,
) -> Result<UploadSummary, String> {
    let source = PathBuf::from(local_path.trim());
    let metadata = fs::metadata(&source).map_err(|error| format!("读取本地路径失败: {error}"))?;
    let target = load_target(&state, &deployment_id)?;
    let base = destination_base(&target, &remote_dir)?;
    let name = entry_name(&source.to_string_lossy()).ok_or_else(|| "本地文件名无效".to_string())?;

    if metadata.is_file() {
        upload_files(&target, &base, &[(name, source, metadata.len())])
    } else if metadata.is_dir() {
        let root = join_entry(&base, &name, target.kind == "filesystem");
        let files = collect_local_files(&source)?;
        upload_files(&target, &root, &files)
    } else {
        Err("只支持上传文件或目录".to_string())
    }
}

#[tauri::command(async)]
pub fn download_ftp_entry(
    state: State<'_, AppState>,
    deployment_id: String,
    remote_path: String,
    local_dir: String,
    is_dir: bool,
) -> Result<String, String> {
    let target = load_target(&state, &deployment_id)?;
    let local_root = PathBuf::from(local_dir.trim());
    if !local_root.is_dir() {
        return Err(format!("本地目标目录不存在: {}", local_root.display()));
    }

    let source = if target.kind == "filesystem" {
        remote_path.trim().to_string()
    } else {
        resolve_remote_path(&target.remote_path, &remote_path)
    };
    let name = entry_name(&source).ok_or_else(|| "远程路径无效".to_string())?;
    let destination = local_root.join(&name);

    if target.kind == "filesystem" {
        copy_local_entry(Path::new(&source), &destination)?;
    } else {
        runner::download_from_target(&target, &source, &local_root, is_dir)?;
    }
    Ok(destination.to_string_lossy().to_string())
}

#[tauri::command(async)]
pub fn delete_ftp_entry(
    state: State<'_, AppState>,
    deployment_id: String,
    path: String,
    is_dir: bool,
) -> Result<(), String> {
    let target = load_target(&state, &deployment_id)?;
    let resolved = if target.kind == "filesystem" {
        path.trim().to_string()
    } else {
        resolve_remote_path(&target.remote_path, &path)
    };

    if resolved.trim_matches(['/', '\\']).is_empty() {
        return Err("不能删除根目录".to_string());
    }
    if resolved.trim_end_matches(['/', '\\']) == target.remote_path.trim_end_matches(['/', '\\']) {
        return Err("不能删除项目部署目录本身".to_string());
    }

    if target.kind == "filesystem" {
        if Path::new(&resolved).parent().is_none() {
            return Err("不能删除磁盘根目录".to_string());
        }
        let metadata =
            fs::symlink_metadata(&resolved).map_err(|error| format!("路径不存在: {error}"))?;
        if metadata.is_dir() {
            fs::remove_dir_all(&resolved).map_err(|error| format!("删除目录失败: {error}"))
        } else {
            fs::remove_file(&resolved).map_err(|error| format!("删除文件失败: {error}"))
        }
    } else {
        if !runner::target_path_exists(&target, &resolved)? {
            return Err("远程路径不存在".to_string());
        }
        let flags = if is_dir { "-rf" } else { "-f" };
        let (success, output) = runner::capture_target_command(
            &target,
            "rm",
            &[flags.to_string(), "--".to_string(), resolved],
        )?;
        if !success {
            return Err(format!("删除失败: {}", output.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_output_is_parsed_with_directories_first() {
        let output = "f\t12\t1700000001.5\t/data/app/.env\nd\t4096\t1700000000.25\t/data/app/src\nl\t3\t1700000002\t/data/app/link\n";
        let entries = parse_find_output(output);

        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].name, "src");
        assert_eq!(entries[0].modified, 1_700_000_000);
        assert_eq!(entries[1].name, ".env");
        assert_eq!(entries[1].size, 12);
        assert_eq!(entries[1].modified, 1_700_000_001);
        assert!(!entries[2].is_dir);
    }

    #[test]
    fn remote_paths_resolve_against_deployment_root() {
        assert_eq!(resolve_remote_path("/data/app", ""), "/data/app");
        assert_eq!(resolve_remote_path("/data/app/", "src/"), "/data/app/src");
        assert_eq!(resolve_remote_path("/data/app", "/etc"), "/etc");
        assert_eq!(resolve_remote_path("/", "src"), "/src");
    }

    #[test]
    fn remote_parent_stops_at_root() {
        assert_eq!(remote_parent("/"), None);
        assert_eq!(remote_parent("/data"), Some("/".to_string()));
        assert_eq!(remote_parent("/data/app/"), Some("/data".to_string()));
    }

    #[test]
    fn local_listing_reports_files_and_directories() {
        let root = std::env::temp_dir().join(format!("phadmin-ftp-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();

        let listing = list_local_directory(root.to_str().unwrap()).unwrap();
        let file = listing
            .entries
            .iter()
            .find(|entry| entry.name == "a.txt")
            .expect("file entry");
        assert!(!file.is_dir);
        assert_eq!(file.size, 5);
        assert_eq!(listing.entries[0].name, "nested");
        assert!(listing.entries[0].is_dir);
        assert!(listing.parent.is_some());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn size_manifest_is_parsed() {
        let sizes = parse_size_manifest("12\tsrc/a.txt\n0\tempty.log\nbad\tline\n");
        assert_eq!(sizes.get("src/a.txt"), Some(&12));
        assert_eq!(sizes.get("empty.log"), Some(&0));
        assert_eq!(sizes.len(), 2);
    }

    #[test]
    fn uploading_the_same_content_is_skipped() {
        let base = std::env::temp_dir().join(format!("phadmin-ftp-upload-{}", std::process::id()));
        let source = base.join("source");
        let destination = base.join("destination");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(&destination).unwrap();
        fs::write(source.join("a.txt"), b"hello").unwrap();
        fs::write(source.join("sub/b.txt"), b"world").unwrap();

        let target = runner::Target {
            remote_path: destination.to_string_lossy().to_string(),
            kind: "filesystem".to_string(),
            host: String::new(),
            port: 22,
            username: String::new(),
            key_path: String::new(),
            password: None,
            passphrase: None,
        };
        let root = destination.to_string_lossy().to_string();

        let files = collect_local_files(&source).unwrap();
        let first = upload_files(&target, &root, &files).unwrap();
        assert_eq!(first.uploaded, 2);
        assert_eq!(first.skipped, 0);

        let second = upload_files(&target, &root, &files).unwrap();
        assert_eq!(second.uploaded, 0);
        assert_eq!(second.skipped, 2);

        fs::write(source.join("a.txt"), b"changed").unwrap();
        let files = collect_local_files(&source).unwrap();
        let third = upload_files(&target, &root, &files).unwrap();
        assert_eq!(third.uploaded, 1);
        assert_eq!(third.skipped, 1);
        assert_eq!(
            fs::read_to_string(destination.join("a.txt")).unwrap(),
            "changed"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
