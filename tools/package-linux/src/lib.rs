use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const TARGET: &str = "x86_64-unknown-linux-gnu";

pub fn run(args: &[String]) -> Result<String, String> {
    let cli = parse_args(args)?;
    let root = find_repo_root()?;
    let metadata_raw = command_output(
        "cargo",
        &[
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            TARGET,
        ],
        Some(&root),
    )?;
    let metadata = json::parse(&metadata_raw)?;

    let packages_arr = metadata
        .get("packages")
        .and_then(json::Value::as_array)
        .ok_or("cargo metadata missing packages array")?;
    let mut packages: BTreeMap<String, &json::Value> = BTreeMap::new();
    for pkg in packages_arr {
        if let Some(id) = pkg.get("id").and_then(json::Value::as_str) {
            packages.insert(id.to_string(), pkg);
        }
    }

    let resolve = metadata
        .get("resolve")
        .ok_or("cargo metadata missing resolve object")?;
    let nodes_arr = resolve
        .get("nodes")
        .and_then(json::Value::as_array)
        .ok_or("cargo metadata missing resolve.nodes")?;
    let mut nodes: BTreeMap<String, &json::Value> = BTreeMap::new();
    for node in nodes_arr {
        if let Some(id) = node.get("id").and_then(json::Value::as_str) {
            nodes.insert(id.to_string(), node);
        }
    }

    let root_id = resolve
        .get("root")
        .and_then(json::Value::as_str)
        .ok_or("cargo metadata missing resolve.root")?;
    let root_pkg = packages
        .get(root_id)
        .ok_or("root package not found in metadata")?;
    let root_name = root_pkg
        .get("name")
        .and_then(json::Value::as_str)
        .ok_or("root package missing name")?;
    if root_name != "veil-drop" {
        return Err(format!("Expected root package veil-drop, got {root_name}"));
    }
    let version = root_pkg
        .get("version")
        .and_then(json::Value::as_str)
        .ok_or("root package missing version")?;

    let binary = fs::canonicalize(&cli.binary)
        .map_err(|e| format!("Failed to resolve binary {}: {e}", cli.binary.display()))?;
    let binary_bytes = fs::read(&binary)
        .map_err(|e| format!("Failed to read binary {}: {e}", binary.display()))?;
    validate_elf64_x86_64(&binary_bytes)?;

    let binary_str = binary.to_str().ok_or("Binary path is not valid UTF-8")?;
    let actual_version = command_output(binary_str, &["--version"], None)?;
    if actual_version != format!("veil-drop {version}") {
        return Err("Binary version differs from package version".to_string());
    }

    let revision = command_output("git", &["rev-parse", "HEAD"], Some(&root))?;
    let status = command_output(
        "git",
        &["status", "--porcelain", "--untracked-files=no"],
        Some(&root),
    )?;
    if !status.is_empty() {
        return Err("Tracked source must be clean before packaging".to_string());
    }

    if cli.out.exists() {
        return Err(format!(
            "Output directory already exists: {}",
            cli.out.display()
        ));
    }
    fs::create_dir_all(&cli.out).map_err(|e| {
        format!(
            "Failed to create output directory {}: {e}",
            cli.out.display()
        )
    })?;
    let bundle = cli.out.join("bundle");
    fs::create_dir(&bundle).map_err(|e| format!("Failed to create bundle directory: {e}"))?;

    copy_file_preserving_mode(&binary, &bundle.join("veil-drop"))?;
    for name in ["LICENSE", "SECURITY.md"] {
        copy_file_preserving_mode(&root.join(name), &bundle.join(name))?;
    }
    copy_file_preserving_mode(
        &root.join("docs/install-linux.md"),
        &bundle.join("INSTALL.md"),
    )?;

    let mut selected: BTreeSet<String> = BTreeSet::new();
    let mut pending: Vec<String> = vec![root_id.to_string()];
    while let Some(package_id) = pending.pop() {
        if !selected.insert(package_id.clone()) {
            continue;
        }
        if let Some(node) = nodes.get(&package_id) {
            if let Some(deps) = node.get("deps").and_then(json::Value::as_array) {
                for dep in deps {
                    let is_normal_or_build = dep
                        .get("dep_kinds")
                        .and_then(json::Value::as_array)
                        .map(|kinds| {
                            kinds.iter().any(|k| match k.get("kind") {
                                Some(json::Value::Null) | None => true,
                                Some(json::Value::String(s)) => s == "build",
                                _ => false,
                            })
                        })
                        .unwrap_or(false);
                    if is_normal_or_build {
                        if let Some(pkg_id) = dep.get("pkg").and_then(json::Value::as_str) {
                            pending.push(pkg_id.to_string());
                        }
                    }
                }
            }
        }
    }

    let mut inventory_json: Vec<json::Value> = Vec::new();
    let mut notice_lines: Vec<String> = Vec::new();
    for package_id in &selected {
        if package_id == root_id {
            continue;
        }
        let pkg = packages
            .get(package_id)
            .ok_or_else(|| format!("Missing package metadata for {package_id}"))?;
        let pkg_name = pkg
            .get("name")
            .and_then(json::Value::as_str)
            .ok_or("Package missing name")?;
        let pkg_version = pkg
            .get("version")
            .and_then(json::Value::as_str)
            .ok_or("Package missing version")?;
        let pkg_license = pkg.get("license").and_then(json::Value::as_str);
        let manifest_path = pkg
            .get("manifest_path")
            .and_then(json::Value::as_str)
            .ok_or("Package missing manifest_path")?;
        let directory = Path::new(manifest_path)
            .parent()
            .ok_or("Package manifest_path has no parent directory")?;

        let mut texts: BTreeSet<PathBuf> = BTreeSet::new();
        for entry in fs::read_dir(directory)
            .map_err(|e| format!("Failed to read {}: {e}", directory.display()))?
        {
            let entry = entry.map_err(|e| format!("Failed to read dir entry: {e}"))?;
            let path = entry.path();
            if path.is_file() {
                if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
                    if is_license_filename(file_name) {
                        texts.insert(path);
                    }
                }
            }
        }
        if let Some(license_file) = pkg.get("license_file").and_then(json::Value::as_str) {
            if !license_file.is_empty() {
                texts.insert(directory.join(license_file));
            }
        }
        let license_str = match pkg_license {
            Some(l) if !l.is_empty() && !texts.is_empty() => l,
            _ => return Err(format!("Review missing license information: {pkg_name}")),
        };

        let dest = bundle
            .join("third_party")
            .join(format!("{pkg_name}-{pkg_version}"));
        fs::create_dir_all(&dest)
            .map_err(|e| format!("Failed to create {}: {e}", dest.display()))?;
        for text in texts {
            let file_name = text.file_name().ok_or("License file has no file name")?;
            copy_file_preserving_mode(&text, &dest.join(file_name))?;
        }

        let mut entry_obj = Vec::new();
        for key in ["name", "version", "license", "source", "checksum"] {
            let val = pkg.get(key).cloned().unwrap_or(json::Value::Null);
            entry_obj.push((key.to_string(), val));
        }
        inventory_json.push(json::Value::Object(entry_obj));
        notice_lines.push(format!("- {pkg_name} {pkg_version}: {license_str}\n"));
    }

    let sysroot = PathBuf::from(command_output(
        "rustc",
        &["--print", "sysroot"],
        Some(&root),
    )?);
    let runtime = sysroot.join("share/doc/rust");
    let runtime_dest = bundle.join("third_party/rust-runtime");
    fs::create_dir_all(&runtime_dest)
        .map_err(|e| format!("Failed to create rust-runtime dir: {e}"))?;
    for name in ["COPYRIGHT-library.html", "COPYRIGHT.html"] {
        copy_file_preserving_mode(&runtime.join(name), &runtime_dest.join(name))?;
    }
    let licenses_dir = runtime.join("licenses");
    for name in ["MIT.txt", "Apache-2.0.txt", "LLVM-exception.txt"] {
        if !licenses_dir.join(name).is_file() {
            return Err(format!("Missing Rust runtime license: {name}"));
        }
    }
    copy_dir_recursive(&licenses_dir, &runtime_dest.join("licenses"))?;

    let cargo_lock_bytes =
        fs::read(root.join("Cargo.lock")).map_err(|e| format!("Failed to read Cargo.lock: {e}"))?;
    let rustc_version = command_output("rustc", &["-vV"], Some(&root))?;
    let manifest = json::Value::Object(vec![
        ("source_revision".to_string(), json::Value::String(revision)),
        (
            "target".to_string(),
            json::Value::String(TARGET.to_string()),
        ),
        (
            "version".to_string(),
            json::Value::String(version.to_string()),
        ),
        ("rustc".to_string(), json::Value::String(rustc_version)),
        (
            "dependencies".to_string(),
            json::Value::Array(inventory_json),
        ),
        (
            "cargo_lock_sha256".to_string(),
            json::Value::String(sha256_hex(&cargo_lock_bytes)),
        ),
    ]);
    fs::write(
        bundle.join("BUILD.json"),
        format!("{}\n", manifest.to_pretty_string()),
    )
    .map_err(|e| format!("Failed to write BUILD.json: {e}"))?;

    let mut notices = String::from(
        "# Third-party notices\n\nSelected normal/build dependencies for the Linux target.\n\
         Original license and notice texts are retained in third_party/.\n\
         Rust runtime texts and COPYRIGHT-library.html are included separately.\n\
         System shared libraries are not redistributed. See INSTALL.md for runtime scope.\n\n",
    );
    for line in notice_lines {
        notices.push_str(&line);
    }
    fs::write(bundle.join("THIRD_PARTY_NOTICES.md"), notices)
        .map_err(|e| format!("Failed to write THIRD_PARTY_NOTICES.md: {e}"))?;

    let bundle_files = collect_sorted_files(&bundle)?;
    let mut sums = Vec::with_capacity(bundle_files.len());
    for (rel_posix, path) in &bundle_files {
        let data = fs::read(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        sums.push(format!("{}  {rel_posix}", sha256_hex(&data)));
    }
    fs::write(bundle.join("SHA256SUMS"), format!("{}\n", sums.join("\n")))
        .map_err(|e| format!("Failed to write bundle SHA256SUMS: {e}"))?;

    let archive_name = format!("veil-drop-{version}-{TARGET}.zip");
    let archive_path = cli.out.join(&archive_name);
    write_archive(&bundle, &archive_path)?;

    let archive_bytes = fs::read(&archive_path)
        .map_err(|e| format!("Failed to read archive {}: {e}", archive_path.display()))?;
    fs::write(
        cli.out.join("SHA256SUMS"),
        format!("{}  {archive_name}\n", sha256_hex(&archive_bytes)),
    )
    .map_err(|e| format!("Failed to write outer SHA256SUMS: {e}"))?;

    Ok(format!(
        "Created Linux candidate and notices: {archive_name}"
    ))
}

struct CliArgs {
    binary: PathBuf,
    out: PathBuf,
}

fn parse_args(args: &[String]) -> Result<CliArgs, String> {
    let mut binary: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--binary" {
            i += 1;
            let val = args.get(i).ok_or("Missing value for --binary")?;
            binary = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--binary=") {
            binary = Some(PathBuf::from(val));
        } else if arg == "--out" {
            i += 1;
            let val = args.get(i).ok_or("Missing value for --out")?;
            out = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--out=") {
            out = Some(PathBuf::from(val));
        } else if arg == "-h" || arg == "--help" {
            return Err("Usage: package-linux --binary <PATH> --out <PATH>".to_string());
        } else {
            return Err(format!("Unknown argument: {arg}"));
        }
        i += 1;
    }
    let binary = binary.ok_or("Required argument missing: --binary")?;
    let out = out.ok_or("Required argument missing: --out")?;
    Ok(CliArgs { binary, out })
}

fn find_repo_root() -> Result<PathBuf, String> {
    let mut dir =
        std::env::current_dir().map_err(|e| format!("Failed to get current directory: {e}"))?;
    loop {
        if dir.join("Cargo.toml").is_file() && dir.join("docs/install-linux.md").is_file() {
            return Ok(dir);
        }
        if !dir.pop() {
            return Err("Could not locate veil-drop repository root".to_string());
        }
    }
}

fn command_output(program: &str, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("Failed to execute {program}: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{program} exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|e| format!("{program} output was not valid UTF-8: {e}"))?;
    Ok(stdout.trim().to_string())
}

pub fn validate_elf64_x86_64(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 20 || &bytes[0..6] != b"\x7fELF\x02\x01" || &bytes[18..20] != b"\x3e\x00" {
        return Err("Expected little-endian ELF64 x86_64".to_string());
    }
    Ok(())
}

pub fn is_license_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for prefix in ["license", "licence", "copying", "notice"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.is_empty()
                || rest.starts_with('.')
                || rest.starts_with('_')
                || rest.starts_with('-')
            {
                return true;
            }
        }
    }
    false
}

fn copy_file_preserving_mode(src: &Path, dst: &Path) -> Result<(), String> {
    fs::copy(src, dst)
        .map_err(|e| format!("Failed to copy {} to {}: {e}", src.display(), dst.display()))?;
    let perms = fs::metadata(src)
        .map_err(|e| format!("Failed to read metadata for {}: {e}", src.display()))?
        .permissions();
    fs::set_permissions(dst, perms)
        .map_err(|e| format!("Failed to set permissions on {}: {e}", dst.display()))?;
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("Failed to create directory {}: {e}", dst.display()))?;
    for entry in
        fs::read_dir(src).map_err(|e| format!("Failed to read directory {}: {e}", src.display()))?
    {
        let entry = entry.map_err(|e| format!("Failed to read entry: {e}"))?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if path.is_file() {
            copy_file_preserving_mode(&path, &target)?;
        }
    }
    Ok(())
}

fn collect_sorted_files(root: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out = Vec::new();
    collect_files_rec(root, root, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn collect_files_rec(
    base: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    for entry in
        fs::read_dir(dir).map_err(|e| format!("Failed to read directory {}: {e}", dir.display()))?
    {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {e}"))?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_rec(base, &path, out)?;
        } else if path.is_file() {
            let rel = path
                .strip_prefix(base)
                .map_err(|e| format!("Failed to compute relative path: {e}"))?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_posix, path));
        }
    }
    Ok(())
}

/// Write a ZIP archive containing all files in `bundle`, sorted by POSIX relative path.
///
/// Rust distribution files can have epoch timestamps. ZIP starts in 1980;
/// clamp only unsupported timestamps, retaining bytes and executable modes.
pub fn write_archive(bundle: &Path, archive: &Path) -> Result<(), String> {
    let files = collect_sorted_files(bundle)?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(archive)
        .map_err(|e| format!("Failed to create archive {}: {e}", archive.display()))?;

    struct CentralEntry {
        name: Vec<u8>,
        crc: u32,
        size: u32,
        dos_time: u16,
        dos_date: u16,
        external_attr: u32,
        local_offset: u32,
        flags: u16,
    }

    let mut central: Vec<CentralEntry> = Vec::with_capacity(files.len());
    let mut offset: u64 = 0;

    for (rel_posix, path) in files {
        let data =
            fs::read(&path).map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        let meta =
            fs::metadata(&path).map_err(|e| format!("Failed to stat {}: {e}", path.display()))?;
        let size = u32::try_from(data.len())
            .map_err(|_| format!("File too large for ZIP32: {}", path.display()))?;
        let local_offset =
            u32::try_from(offset).map_err(|_| "Archive exceeds ZIP32 offset limit".to_string())?;
        let crc = crc32(&data);
        let (dos_date, dos_time) = system_time_to_dos(meta.modified().unwrap_or(UNIX_EPOCH));
        let unix_mode = file_unix_mode(&meta);
        let external_attr = unix_mode << 16;
        let name_bytes = rel_posix.into_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| "Archive entry path too long".to_string())?;
        let flags: u16 = if name_bytes.iter().any(|&b| b >= 0x80) {
            1 << 11
        } else {
            0
        };

        // Local file header (30 bytes + filename)
        let mut lfh = Vec::with_capacity(30 + name_bytes.len());
        lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // signature
        lfh.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        lfh.extend_from_slice(&flags.to_le_bytes()); // general purpose bit flag
        lfh.extend_from_slice(&0u16.to_le_bytes()); // compression method: STORE
        lfh.extend_from_slice(&dos_time.to_le_bytes());
        lfh.extend_from_slice(&dos_date.to_le_bytes());
        lfh.extend_from_slice(&crc.to_le_bytes());
        lfh.extend_from_slice(&size.to_le_bytes()); // compressed size
        lfh.extend_from_slice(&size.to_le_bytes()); // uncompressed size
        lfh.extend_from_slice(&name_len.to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        lfh.extend_from_slice(&name_bytes);

        write_all(&mut out, &lfh)?;
        write_all(&mut out, &data)?;
        offset += (lfh.len() + data.len()) as u64;

        central.push(CentralEntry {
            name: name_bytes,
            crc,
            size,
            dos_time,
            dos_date,
            external_attr,
            local_offset,
            flags,
        });
    }

    let cd_offset = u32::try_from(offset)
        .map_err(|_| "Archive exceeds ZIP32 central directory offset limit".to_string())?;
    let mut cd_size: u64 = 0;

    for entry in &central {
        let name_len = u16::try_from(entry.name.len())
            .map_err(|_| "Archive entry path too long".to_string())?;
        let mut cdfh = Vec::with_capacity(46 + entry.name.len());
        cdfh.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // signature
        cdfh.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // version made by: Unix, 2.0
        cdfh.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        cdfh.extend_from_slice(&entry.flags.to_le_bytes());
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // compression method: STORE
        cdfh.extend_from_slice(&entry.dos_time.to_le_bytes());
        cdfh.extend_from_slice(&entry.dos_date.to_le_bytes());
        cdfh.extend_from_slice(&entry.crc.to_le_bytes());
        cdfh.extend_from_slice(&entry.size.to_le_bytes());
        cdfh.extend_from_slice(&entry.size.to_le_bytes());
        cdfh.extend_from_slice(&name_len.to_le_bytes());
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        cdfh.extend_from_slice(&0u16.to_le_bytes()); // internal file attributes
        cdfh.extend_from_slice(&entry.external_attr.to_le_bytes());
        cdfh.extend_from_slice(&entry.local_offset.to_le_bytes());
        cdfh.extend_from_slice(&entry.name);

        write_all(&mut out, &cdfh)?;
        cd_size += cdfh.len() as u64;
    }

    let entry_count =
        u16::try_from(central.len()).map_err(|_| "Too many entries for ZIP32".to_string())?;
    let cd_size_u32 =
        u32::try_from(cd_size).map_err(|_| "Central directory exceeds ZIP32 limit".to_string())?;

    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes()); // EOCD signature
    eocd.extend_from_slice(&0u16.to_le_bytes()); // disk number
    eocd.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
    eocd.extend_from_slice(&entry_count.to_le_bytes());
    eocd.extend_from_slice(&entry_count.to_le_bytes());
    eocd.extend_from_slice(&cd_size_u32.to_le_bytes());
    eocd.extend_from_slice(&cd_offset.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes()); // comment len

    write_all(&mut out, &eocd)?;
    out.flush()
        .map_err(|e| format!("Failed to flush archive: {e}"))?;
    Ok(())
}

fn write_all(file: &mut File, buf: &[u8]) -> Result<(), String> {
    file.write_all(buf)
        .map_err(|e| format!("Failed to write archive: {e}"))
}

#[cfg(unix)]
fn file_unix_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn file_unix_mode(_meta: &fs::Metadata) -> u32 {
    0o100644
}

fn system_time_to_dos(time: SystemTime) -> (u16, u16) {
    let secs = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => 0,
    };
    let (year, month, day, hour, minute, second) = unix_secs_to_utc(secs);
    if year < 1980 {
        return ((1 << 5) | 1, 0);
    }
    if year > 2107 {
        let dos_date = ((2107 - 1980) << 9) | (12 << 5) | 31;
        let dos_time = (23 << 11) | (59 << 5) | (58 / 2);
        return (dos_date, dos_time);
    }
    let dos_date = (((year - 1980) as u16) << 9) | ((month as u16) << 5) | (day as u16);
    let dos_time = ((hour as u16) << 11) | ((minute as u16) << 5) | ((second / 2) as u16);
    (dos_date, dos_time)
}

fn unix_secs_to_utc(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32, hour, minute, second)
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{word:08x}");
    }
    hex
}

pub mod json {
    #[derive(Debug, Clone, PartialEq)]
    pub enum Value {
        Null,
        Bool(bool),
        Number(String),
        String(String),
        Array(Vec<Value>),
        Object(Vec<(String, Value)>),
    }

    impl Value {
        pub fn get(&self, key: &str) -> Option<&Value> {
            match self {
                Value::Object(entries) => {
                    entries.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
                }
                _ => None,
            }
        }

        pub fn as_str(&self) -> Option<&str> {
            match self {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            }
        }

        pub fn as_array(&self) -> Option<&[Value]> {
            match self {
                Value::Array(arr) => Some(arr.as_slice()),
                _ => None,
            }
        }

        pub fn to_pretty_string(&self) -> String {
            let mut out = String::new();
            self.write_pretty(&mut out, 0);
            out
        }

        fn write_pretty(&self, out: &mut String, indent: usize) {
            match self {
                Value::Null => out.push_str("null"),
                Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                Value::Number(n) => out.push_str(n),
                Value::String(s) => write_escaped_string(out, s),
                Value::Array(items) => {
                    if items.is_empty() {
                        out.push_str("[]");
                        return;
                    }
                    out.push_str("[\n");
                    for (idx, item) in items.iter().enumerate() {
                        push_indent(out, indent + 2);
                        item.write_pretty(out, indent + 2);
                        if idx + 1 < items.len() {
                            out.push(',');
                        }
                        out.push('\n');
                    }
                    push_indent(out, indent);
                    out.push(']');
                }
                Value::Object(entries) => {
                    if entries.is_empty() {
                        out.push_str("{}");
                        return;
                    }
                    out.push_str("{\n");
                    for (idx, (k, v)) in entries.iter().enumerate() {
                        push_indent(out, indent + 2);
                        write_escaped_string(out, k);
                        out.push_str(": ");
                        v.write_pretty(out, indent + 2);
                        if idx + 1 < entries.len() {
                            out.push(',');
                        }
                        out.push('\n');
                    }
                    push_indent(out, indent);
                    out.push('}');
                }
            }
        }
    }

    fn push_indent(out: &mut String, spaces: usize) {
        for _ in 0..spaces {
            out.push(' ');
        }
    }

    fn write_escaped_string(out: &mut String, s: &str) {
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\x08' => out.push_str("\\b"),
                '\x0c' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    use std::fmt::Write;
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }

    pub fn parse(input: &str) -> Result<Value, String> {
        let mut parser = Parser {
            src: input,
            bytes: input.as_bytes(),
            pos: 0,
        };
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(format!("Trailing JSON content at byte {}", parser.pos));
        }
        Ok(value)
    }

    struct Parser<'a> {
        src: &'a str,
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> Parser<'a> {
        fn skip_ws(&mut self) {
            while self.pos < self.bytes.len()
                && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
            {
                self.pos += 1;
            }
        }

        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn parse_value(&mut self) -> Result<Value, String> {
            self.skip_ws();
            match self.peek() {
                Some(b'{') => self.parse_object(),
                Some(b'[') => self.parse_array(),
                Some(b'"') => self.parse_string().map(Value::String),
                Some(b't') => {
                    self.expect_literal(b"true")?;
                    Ok(Value::Bool(true))
                }
                Some(b'f') => {
                    self.expect_literal(b"false")?;
                    Ok(Value::Bool(false))
                }
                Some(b'n') => {
                    self.expect_literal(b"null")?;
                    Ok(Value::Null)
                }
                Some(b'-' | b'0'..=b'9') => self.parse_number(),
                Some(b) => Err(format!("Unexpected byte 0x{b:02x} at {}", self.pos)),
                None => Err("Unexpected end of JSON input".to_string()),
            }
        }

        fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
            if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
                self.pos += lit.len();
                Ok(())
            } else {
                Err(format!("Invalid JSON literal at byte {}", self.pos))
            }
        }

        fn parse_object(&mut self) -> Result<Value, String> {
            self.pos += 1; // '{'
            self.skip_ws();
            let mut entries = Vec::new();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Value::Object(entries));
            }
            loop {
                self.skip_ws();
                let key = self.parse_string()?;
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return Err(format!("Expected ':' at byte {}", self.pos));
                }
                self.pos += 1;
                let val = self.parse_value()?;
                entries.push((key, val));
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(Value::Object(entries));
                    }
                    _ => return Err(format!("Expected ',' or '}}' at byte {}", self.pos)),
                }
            }
        }

        fn parse_array(&mut self) -> Result<Value, String> {
            self.pos += 1; // '['
            self.skip_ws();
            let mut items = Vec::new();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            loop {
                items.push(self.parse_value()?);
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(Value::Array(items));
                    }
                    _ => return Err(format!("Expected ',' or ']' at byte {}", self.pos)),
                }
            }
        }

        fn parse_string(&mut self) -> Result<String, String> {
            if self.peek() != Some(b'"') {
                return Err(format!("Expected '\"' at byte {}", self.pos));
            }
            self.pos += 1;
            let mut out = String::new();
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                match b {
                    b'"' => {
                        self.pos += 1;
                        return Ok(out);
                    }
                    b'\\' => {
                        self.pos += 1;
                        let esc = *self
                            .bytes
                            .get(self.pos)
                            .ok_or("Unterminated escape sequence")?;
                        self.pos += 1;
                        match esc {
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            b'b' => out.push('\x08'),
                            b'f' => out.push('\x0c'),
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'u' => {
                                let code = self.parse_hex4()?;
                                if (0xD800..=0xDBFF).contains(&code) {
                                    if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                        return Err("Invalid UTF-16 surrogate pair".to_string());
                                    }
                                    self.pos += 2;
                                    let low = self.parse_hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&low) {
                                        return Err("Invalid UTF-16 low surrogate".to_string());
                                    }
                                    let cp = 0x10000
                                        + (((u32::from(code) - 0xD800) << 10)
                                            | (u32::from(low) - 0xDC00));
                                    let ch =
                                        char::from_u32(cp).ok_or("Invalid Unicode scalar value")?;
                                    out.push(ch);
                                } else {
                                    let ch = char::from_u32(u32::from(code))
                                        .ok_or("Invalid Unicode escape")?;
                                    out.push(ch);
                                }
                            }
                            _ => return Err(format!("Invalid JSON escape \\{}", esc as char)),
                        }
                    }
                    _ => {
                        let start = self.pos;
                        while self.pos < self.bytes.len()
                            && !matches!(self.bytes[self.pos], b'"' | b'\\')
                        {
                            self.pos += 1;
                        }
                        out.push_str(&self.src[start..self.pos]);
                    }
                }
            }
            Err("Unterminated JSON string".to_string())
        }

        fn parse_hex4(&mut self) -> Result<u16, String> {
            let slice = self
                .bytes
                .get(self.pos..self.pos + 4)
                .ok_or("Truncated \\uXXXX escape")?;
            let s = std::str::from_utf8(slice).map_err(|_| "Invalid \\uXXXX escape")?;
            let val = u16::from_str_radix(s, 16).map_err(|_| "Invalid hex in \\uXXXX escape")?;
            self.pos += 4;
            Ok(val)
        }

        fn parse_number(&mut self) -> Result<Value, String> {
            let start = self.pos;
            if self.peek() == Some(b'-') {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.peek() == Some(b'.') {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            if matches!(self.peek(), Some(b'e' | b'E')) {
                self.pos += 1;
                if matches!(self.peek(), Some(b'+' | b'-')) {
                    self.pos += 1;
                }
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            let num =
                std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "Invalid number")?;
            Ok(Value::Number(num.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct ZipEntryInfo {
        name: String,
        year: u16,
        external_attr: u32,
        data: Vec<u8>,
    }

    fn read_zip_entries(path: &Path) -> Vec<ZipEntryInfo> {
        let bytes = fs::read(path).expect("read zip");
        // Locate End of Central Directory (no comment)
        let eocd_pos = bytes
            .windows(4)
            .rposition(|w| w == 0x0605_4b50u32.to_le_bytes())
            .expect("EOCD signature");
        let count = u16::from_le_bytes([bytes[eocd_pos + 10], bytes[eocd_pos + 11]]) as usize;
        let cd_offset = u32::from_le_bytes([
            bytes[eocd_pos + 16],
            bytes[eocd_pos + 17],
            bytes[eocd_pos + 18],
            bytes[eocd_pos + 19],
        ]) as usize;

        let mut entries = Vec::with_capacity(count);
        let mut pos = cd_offset;
        for _ in 0..count {
            assert_eq!(&bytes[pos..pos + 4], &0x0201_4b50u32.to_le_bytes());
            let dos_date = u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]);
            let year = 1980 + ((dos_date >> 9) & 0x7f);
            let comp_size = u32::from_le_bytes([
                bytes[pos + 20],
                bytes[pos + 21],
                bytes[pos + 22],
                bytes[pos + 23],
            ]) as usize;
            let name_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
            let extra_len = u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]) as usize;
            let comment_len = u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]) as usize;
            let external_attr = u32::from_le_bytes([
                bytes[pos + 38],
                bytes[pos + 39],
                bytes[pos + 40],
                bytes[pos + 41],
            ]);
            let local_offset = u32::from_le_bytes([
                bytes[pos + 42],
                bytes[pos + 43],
                bytes[pos + 44],
                bytes[pos + 45],
            ]) as usize;
            let name = String::from_utf8(bytes[pos + 46..pos + 46 + name_len].to_vec())
                .expect("utf-8 entry name");

            assert_eq!(
                &bytes[local_offset..local_offset + 4],
                &0x0403_4b50u32.to_le_bytes()
            );
            let lfh_name_len =
                u16::from_le_bytes([bytes[local_offset + 26], bytes[local_offset + 27]]) as usize;
            let lfh_extra_len =
                u16::from_le_bytes([bytes[local_offset + 28], bytes[local_offset + 29]]) as usize;
            let data_start = local_offset + 30 + lfh_name_len + lfh_extra_len;
            let data = bytes[data_start..data_start + comp_size].to_vec();

            entries.push(ZipEntryInfo {
                name,
                year,
                external_attr,
                data,
            });
            pos += 46 + name_len + extra_len + comment_len;
        }
        entries
    }

    #[test]
    fn test_epoch_license_timestamp_keeps_text_and_executable_mode() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "veil-drop-archive-test-{}-{unique}",
            std::process::id()
        ));
        let bundle = root.join("bundle");
        fs::create_dir_all(&bundle).expect("create bundle dir");

        let license_path = bundle.join("LICENSE");
        let license_bytes = b"synthetic license text\n";
        fs::write(&license_path, license_bytes).expect("write LICENSE");
        // Set mtime to UNIX epoch (1970-01-01 00:00:00 UTC)
        let license_file = OpenOptions::new()
            .write(true)
            .open(&license_path)
            .expect("open LICENSE");
        license_file
            .set_modified(UNIX_EPOCH)
            .expect("set epoch mtime");

        let binary_path = bundle.join("veil-drop");
        let binary_bytes = b"synthetic executable";
        fs::write(&binary_path, binary_bytes).expect("write binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&binary_path, fs::Permissions::from_mode(0o755))
                .expect("chmod 0755");
        }

        let archive = root.join("candidate.zip");
        write_archive(&bundle, &archive).expect("write_archive");

        // Exclusive create must fail if archive already exists
        assert!(write_archive(&bundle, &archive).is_err());

        let entries = read_zip_entries(&archive);
        assert_eq!(entries.len(), 2);

        let lic = entries
            .iter()
            .find(|e| e.name == "LICENSE")
            .expect("LICENSE entry");
        assert_eq!(lic.data, license_bytes);
        assert_eq!(lic.year, 1980);

        let bin = entries
            .iter()
            .find(|e| e.name == "veil-drop")
            .expect("veil-drop entry");
        assert_eq!(bin.data, binary_bytes);
        #[cfg(unix)]
        assert_eq!((bin.external_attr >> 16) & 0o777, 0o755);
        #[cfg(not(unix))]
        assert_ne!(bin.external_attr, 0);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn test_validate_elf64_x86_64() {
        let mut valid = [0u8; 20];
        valid[0..6].copy_from_slice(b"\x7fELF\x02\x01");
        valid[18..20].copy_from_slice(b"\x3e\x00");
        assert!(validate_elf64_x86_64(&valid).is_ok());

        let mut wrong_arch = valid;
        wrong_arch[18..20].copy_from_slice(b"\xb7\x00");
        assert!(validate_elf64_x86_64(&wrong_arch).is_err());
        assert!(validate_elf64_x86_64(b"short").is_err());
    }

    #[test]
    fn test_is_license_filename() {
        assert!(is_license_filename("LICENSE"));
        assert!(is_license_filename("LICENSE-MIT"));
        assert!(is_license_filename("LICENCE.txt"));
        assert!(is_license_filename("COPYING_APACHE"));
        assert!(is_license_filename("notice.md"));
        assert!(!is_license_filename("LICENSED.txt"));
        assert!(!is_license_filename("README.md"));
    }

    #[test]
    fn test_json_roundtrip() {
        let raw = r#"{"name":"veil-drop","deps":[null,true,false,42,"a\"b\\c\n"]}"#;
        let parsed = json::parse(raw).expect("parse json");
        assert_eq!(
            parsed.get("name").and_then(json::Value::as_str),
            Some("veil-drop")
        );
        let pretty = parsed.to_pretty_string();
        let reparsed = json::parse(&pretty).expect("reparse pretty json");
        assert_eq!(parsed, reparsed);
    }
}
