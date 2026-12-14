//! Files: listing scripts, output parsing and the small path / name helpers.
//! Rigs has no SFTP, so each directory is one shell command whose output is
//! NUL-separated (odd names, newlines and tabs in names are safe).

use crate::ssh::sh_quote;
use std::collections::HashSet;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    /// `find -printf %y`: d f l b c p s.
    pub ftype: char,
    /// A directory, or a link that resolves to one.
    pub is_dir: bool,
    pub link: Option<String>,
    pub broken: bool,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
    pub owner: String,
    pub group: String,
}

impl Entry {
    pub fn hidden(&self) -> bool {
        self.name.starts_with('.')
    }
    pub fn is_link(&self) -> bool {
        self.ftype == 'l'
    }
}

/// A folder's `du` size: running, known, or gave up after 8 seconds.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SizeState {
    /// Being measured; the bytes counted so far.
    Calc(u64),
    Done(u64),
    /// Hit the time limit; at least this many bytes.
    Partial(u64),
}

#[derive(Clone, Debug, Default)]
pub struct Disk {
    pub total: f64,
    pub used: f64,
    pub avail: f64,
    pub mount: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ListError {
    Missing,
    NotDir,
    NoTraverse,
    Denied,
    Other(String),
}

impl ListError {
    pub fn title(&self) -> &'static str {
        match self {
            ListError::Missing => "This folder doesn't exist",
            ListError::NotDir => "That's a file, not a folder",
            ListError::NoTraverse => "You can see this folder, but not open it",
            ListError::Denied => "You don't have access to this folder",
            ListError::Other(_) => "Couldn't list this folder",
        }
    }
    pub fn body(&self, user: &str) -> String {
        match self {
            ListError::Missing => "It may have been moved or deleted.".into(),
            ListError::NotDir => "The path points to a file. Go to its folder to open it.".into(),
            ListError::NoTraverse => format!("{user} has read (r) but not execute (x) permission on it, so its contents can't be opened. Ask the owner to grant x."),
            ListError::Denied => format!("{user} isn't allowed to read it. Its owner or a sudo user can change its permissions."),
            ListError::Other(e) => e.clone(),
        }
    }
}

pub struct Listing {
    pub entries: Vec<Entry>,
    pub disk: Option<Disk>,
}

const LIST_MARK: &str = "__RIGS_LS__";

/// One round trip: the entries of `dir` plus `df` for its mount.
/// GNU find prints `%y %s %T@ %m %u %g %Y %f` then the link target, each
/// record as two NUL-terminated strings. Busybox gets a `stat` loop instead.
pub fn list_script(dir: &str) -> String {
    let q = sh_quote(dir);
    format!(
        r#"d={q}
if ! cd -- "$d" 2>/dev/null; then
  if [ ! -e "$d" ]; then echo __RIGS_ERR__missing
  elif [ ! -d "$d" ]; then echo __RIGS_ERR__notdir
  elif [ -r "$d" ] && [ ! -x "$d" ]; then echo __RIGS_ERR__notraverse
  else echo __RIGS_ERR__denied; fi
  exit 0
fi
if [ ! -r . ]; then echo __RIGS_ERR__denied; exit 0; fi
printf '__RIGS_DF__%s\n' "$(df -B1 -P . 2>/dev/null | tail -n 1)"
printf '{LIST_MARK}\n'
if find . -maxdepth 0 -printf '' >/dev/null 2>&1; then
  find . -mindepth 1 -maxdepth 1 -printf '%y\t%s\t%T@\t%m\t%u\t%g\t%Y\t%f\0%l\0' 2>/dev/null
else
  for f in .* *; do
    case "$f" in .|..) continue;; esac
    [ -e "$f" ] || [ -L "$f" ] || continue
    if [ -L "$f" ]; then y=l; if [ -d "$f" ]; then t=d; elif [ -e "$f" ]; then t=f; else t=N; fi
    elif [ -d "$f" ]; then y=d; t=d; else y=f; t=f; fi
    s=$(stat -c '%s %Y %a %U %G' -- "$f" 2>/dev/null | tr ' ' '\t')
    [ -n "$s" ] || s=$(printf '0\t0\t0\t?\t?')
    printf '%s\t%s\t%s\t%s\0%s\0' "$y" "$s" "$t" "$f" "$(readlink -- "$f" 2>/dev/null)"
  done
fi
true"#
    )
}

pub fn parse_listing(out: &str) -> Result<Listing, ListError> {
    for line in out.lines() {
        if let Some(e) = line.trim().strip_prefix("__RIGS_ERR__") {
            return Err(match e {
                "missing" => ListError::Missing,
                "notdir" => ListError::NotDir,
                "notraverse" => ListError::NoTraverse,
                _ => ListError::Denied,
            });
        }
        if line.starts_with(LIST_MARK) {
            break;
        }
    }
    let disk = out.find("__RIGS_DF__").and_then(|i| {
        let rest = &out[i + "__RIGS_DF__".len()..];
        let line = rest.lines().next().unwrap_or("");
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 6 {
            return None;
        }
        Some(Disk { total: f[1].parse().ok()?, used: f[2].parse().ok()?, avail: f[3].parse().ok()?, mount: f[5..].join(" ") })
    });
    let marker = format!("{LIST_MARK}\n");
    let Some(start) = out.find(&marker) else {
        return Err(ListError::Other("The server returned no listing.".into()));
    };
    let body = &out[start + marker.len()..];
    let parts: Vec<&str> = body.split('\0').collect();
    let mut entries = Vec::new();
    let mut i = 0;
    while i + 1 < parts.len() {
        let (head, target) = (parts[i], parts[i + 1]);
        i += 2;
        if let Some(e) = parse_record(head, target) {
            entries.push(e);
        }
    }
    Ok(Listing { entries, disk })
}

fn parse_record(head: &str, target: &str) -> Option<Entry> {
    let f: Vec<&str> = head.splitn(8, '\t').collect();
    if f.len() < 8 || f[7].is_empty() || f[7] == "." || f[7] == ".." {
        return None;
    }
    let ftype = f[0].chars().next()?;
    let resolved = f[6].chars().next().unwrap_or('f');
    let mtime = f[2].split('.').next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let is_link = ftype == 'l';
    Some(Entry {
        name: f[7].to_owned(),
        ftype,
        is_dir: ftype == 'd' || (is_link && resolved == 'd'),
        link: is_link.then(|| target.to_owned()),
        broken: is_link && (resolved == 'N' || resolved == 'L'),
        size: f[1].parse().unwrap_or(0),
        mtime,
        mode: u32::from_str_radix(f[3], 8).unwrap_or(0),
        owner: f[4].to_owned(),
        group: f[5].to_owned(),
    })
}

/// `dir` + `name` as an absolute path.
pub fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{}/{name}", dir.trim_end_matches('/')) }
}

pub fn parent(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => p[..i].to_owned(),
    }
}

pub fn basename(path: &str) -> String {
    let p = path.trim_end_matches('/');
    p.rsplit('/').next().unwrap_or(p).to_owned()
}

/// Absolute, `//` collapsed, `.` and `..` resolved. `~` expands to `home`.
pub fn normalize(path: &str, cwd: &str, home: &str) -> String {
    let p = path.trim();
    let full = if p == "~" {
        home.to_owned()
    } else if let Some(rest) = p.strip_prefix("~/") {
        join(home, rest)
    } else if p.starts_with('/') {
        p.to_owned()
    } else {
        join(cwd, p)
    };
    let mut out: Vec<&str> = Vec::new();
    for seg in full.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    if out.is_empty() { "/".into() } else { format!("/{}", out.join("/")) }
}

/// `drwxr-xr-x` from the file type and the octal mode (with s/S/t/T).
pub fn perm_string(ftype: char, mode: u32) -> String {
    let lead = match ftype {
        'd' => 'd',
        'l' => 'l',
        'b' => 'b',
        'c' => 'c',
        'p' => 'p',
        's' => 's',
        _ => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(lead);
    let bit = |m: u32, c: char| if mode & m != 0 { c } else { '-' };
    let special = |x: bool, sp: bool, on: char, off: char| match (sp, x) {
        (true, true) => on,
        (true, false) => off,
        (false, true) => 'x',
        (false, false) => '-',
    };
    s.push(bit(0o400, 'r'));
    s.push(bit(0o200, 'w'));
    s.push(special(mode & 0o100 != 0, mode & 0o4000 != 0, 's', 'S'));
    s.push(bit(0o040, 'r'));
    s.push(bit(0o020, 'w'));
    s.push(special(mode & 0o010 != 0, mode & 0o2000 != 0, 's', 'S'));
    s.push(bit(0o004, 'r'));
    s.push(bit(0o002, 'w'));
    s.push(special(mode & 0o001 != 0, mode & 0o1000 != 0, 't', 'T'));
    s
}

pub fn ext(name: &str) -> String {
    let lower = name.to_lowercase();
    match lower.rfind('.') {
        Some(i) if i > 0 && i + 1 < lower.len() => lower[i + 1..].to_owned(),
        _ => String::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileKind {
    Folder,
    Image,
    Code,
    Config,
    Archive,
    Media,
    Doc,
    Text,
    Other,
}

pub fn kind_of(e: &Entry) -> FileKind {
    if e.is_dir {
        return FileKind::Folder;
    }
    kind_of_name(&e.name)
}

pub fn kind_of_name(name: &str) -> FileKind {
    let lower = name.to_lowercase();
    if archive_kind(&lower).is_some() || matches!(ext(&lower).as_str(), "gz" | "bz2" | "xz" | "rar" | "7z" | "zst") {
        return FileKind::Archive;
    }
    match ext(&lower).as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" | "tif" | "tiff" => FileKind::Image,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "py" | "rb" | "go" | "rs" | "java" | "c" | "h" | "cpp" | "hpp" | "cs" | "php" | "sh" | "bash" | "zsh" | "html" | "htm"
        | "css" | "scss" | "sass" | "sql" | "lua" | "pl" | "swift" | "kt" | "vue" | "svelte" => FileKind::Code,
        "json" | "yml" | "yaml" | "toml" | "xml" | "ini" | "conf" | "cfg" | "env" | "service" | "lock" | "properties" => FileKind::Config,
        "mp3" | "m4a" | "wav" | "aac" | "flac" | "ogg" | "oga" | "opus" | "wma" | "aiff" | "mp4" | "m4v" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "flv" => FileKind::Media,
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" => FileKind::Doc,
        "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "rst" => FileKind::Text,
        _ if lower.starts_with('.') || matches!(lower.as_str(), "dockerfile" | "makefile" | "readme" | "license" | "procfile" | "caddyfile") => FileKind::Config,
        _ => FileKind::Other,
    }
}

pub fn kind_icon(k: FileKind) -> &'static str {
    match k {
        FileKind::Folder => "folder",
        FileKind::Image => "file-image",
        FileKind::Code => "file-code",
        FileKind::Config => "file-json",
        FileKind::Archive => "file-archive",
        FileKind::Media => "circle-play",
        FileKind::Doc | FileKind::Text => "file-text",
        FileKind::Other => "file",
    }
}

pub fn kind_label(e: &Entry) -> String {
    if e.is_link() {
        return if e.broken { "Broken link".into() } else if e.is_dir { "Link to folder".into() } else { "Link".into() };
    }
    if e.is_dir {
        return "Folder".into();
    }
    match e.ftype {
        'b' => return "Block device".into(),
        'c' => return "Character device".into(),
        'p' => return "Pipe".into(),
        's' => return "Socket".into(),
        _ => {}
    }
    let x = ext(&e.name);
    if x.is_empty() { "File".into() } else { format!("{} file", x.to_uppercase()) }
}

pub fn kind_label_name(name: &str) -> String {
    let x = ext(name);
    if x.is_empty() { "File".into() } else { format!("{} file", x.to_uppercase()) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Archive {
    TarGz,
    Tar,
    Zip,
}

pub fn archive_kind(name: &str) -> Option<Archive> {
    let l = name.to_lowercase();
    if l.ends_with(".tar.gz") || l.ends_with(".tgz") {
        Some(Archive::TarGz)
    } else if l.ends_with(".tar") {
        Some(Archive::Tar)
    } else if l.ends_with(".zip") {
        Some(Archive::Zip)
    } else {
        None
    }
}

fn archive_stem(name: &str) -> String {
    let l = name.to_lowercase();
    for suf in [".tar.gz", ".tgz", ".tar", ".zip"] {
        if l.ends_with(suf) && name.len() > suf.len() {
            return name[..name.len() - suf.len()].to_owned();
        }
    }
    format!("{name}-extracted")
}

/// Extracts in place when the archive holds one top-level folder, otherwise
/// into a new folder named after it (CtrlOps' rule).
pub fn extract_script(cwd: &str, name: &str, kind: Archive) -> String {
    let (c, d, x) = (sh_quote(cwd), sh_quote(name), sh_quote(&archive_stem(name)));
    let zip = |p: &str| {
        format!(
            "if command -v unzip >/dev/null 2>&1; then unzip -o -q {d} -d {p}; elif command -v bsdtar >/dev/null 2>&1; then bsdtar -xf {d} -C {p}; elif command -v python3 >/dev/null 2>&1; then python3 -m zipfile -e {d} {p}; elif command -v busybox >/dev/null 2>&1; then busybox unzip -o -q {d} -d {p}; else echo RIGS_NO_ZIP_TOOL >&2; exit 1; fi; rm -rf {p}/__MACOSX {p}/.DS_Store 2>/dev/null; true"
        )
    };
    let (list, here, into) = match kind {
        Archive::Zip => (
            format!("if command -v unzip >/dev/null 2>&1; then unzip -Z1 {d}; else python3 -c 'import sys,zipfile;[print(n) for n in zipfile.ZipFile(sys.argv[1]).namelist()]' {d}; fi"),
            zip("."),
            format!("mkdir -p -- {x} && {{ {}; }}", zip(&x)),
        ),
        Archive::TarGz => (format!("tar -tzf {d}"), format!("tar -xzf {d}"), format!("mkdir -p -- {x} && tar -xzf {d} -C {x}")),
        Archive::Tar => (format!("tar -tf {d}"), format!("tar -xf {d}"), format!("mkdir -p -- {x} && tar -xf {d} -C {x}")),
    };
    format!(
        "cd -- {c} || exit 1; L=$({list} 2>/dev/null | sed 's|^\\./||' | grep -v '^$' | grep -v '^__MACOSX' | grep -v '^\\.DS_Store$'); R=$(printf '%s\\n' \"$L\" | cut -d/ -f1 | sort -u | grep -c .); N=$(printf '%s\\n' \"$L\" | grep -c '/'); if [ \"$R\" -eq 1 ] && [ \"$N\" -gt 0 ]; then {here}; else {into}; fi"
    )
}

/// CtrlOps' name rules for new folders and renames.
pub fn validate_name(raw: &str) -> Result<String, String> {
    let n = raw.trim();
    if n.is_empty() {
        return Err("Please enter a name.".into());
    }
    if n.len() > 255 {
        return Err("Name is too long (max 255 characters).".into());
    }
    if n.contains('/') {
        return Err("Name cannot contain \"/\".".into());
    }
    if n.chars().any(|c| (c as u32) < 0x20) {
        return Err("Name cannot contain control characters.".into());
    }
    if n == "." || n == ".." {
        return Err(format!("\"{n}\" is a reserved name. Choose a different one."));
    }
    Ok(n.to_owned())
}

/// System locations that must not be renamed, deleted or chmodded.
pub fn protected(path: &str) -> bool {
    let p = normalize(path, "/", "/");
    if p == "/lost+found" || p.ends_with("/lost+found") {
        return true;
    }
    if p == "/" {
        return true;
    }
    for root in ["/sys", "/proc", "/dev", "/boot"] {
        if p == root || p.starts_with(&format!("{root}/")) {
            return true;
        }
    }
    const EXACT: &[&str] = &[
        "/etc", "/bin", "/sbin", "/lib", "/lib64", "/usr", "/usr/bin", "/usr/sbin", "/usr/lib", "/usr/lib64", "/usr/local", "/usr/local/bin", "/usr/local/lib", "/usr/share", "/opt", "/var",
        "/var/log", "/var/lib", "/var/run", "/var/cache", "/var/spool", "/run", "/tmp", "/home", "/snap", "/srv", "/mnt", "/media", "/root",
    ];
    EXACT.contains(&p.as_str())
}

/// `name copy.ext`, then `name copy 2.ext`, … not in `taken`.
pub fn unique_copy_name(taken: &HashSet<String>, name: &str, is_dir: bool) -> String {
    let (base, ext) = split_ext(name, is_dir);
    let mut n = 1;
    loop {
        let cand = if n == 1 { format!("{base} copy{ext}") } else { format!("{base} copy {n}{ext}") };
        if !taken.contains(&cand) {
            return cand;
        }
        n += 1;
    }
}

/// `name.ext`, then `name 2.ext`, … not in `taken`.
pub fn unique_name(taken: &HashSet<String>, name: &str) -> String {
    if !taken.contains(name) {
        return name.to_owned();
    }
    let (base, ext) = split_ext(name, false);
    let mut n = 2;
    loop {
        let cand = format!("{base} {n}{ext}");
        if !taken.contains(&cand) {
            return cand;
        }
        n += 1;
    }
}

fn split_ext(name: &str, is_dir: bool) -> (String, String) {
    if is_dir || name.starts_with('.') && name[1..].find('.').is_none() {
        return (name.to_owned(), String::new());
    }
    let lower = name.to_lowercase();
    for suf in [".tar.gz", ".tar.bz2", ".tar.xz"] {
        if lower.ends_with(suf) && name.len() > suf.len() {
            let i = name.len() - suf.len();
            return (name[..i].to_owned(), name[i..].to_owned());
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 9 => (name[..i].to_owned(), name[i..].to_owned()),
        _ => (name.to_owned(), String::new()),
    }
}

pub fn is_denied(stderr: &str) -> bool {
    let e = stderr.to_lowercase();
    e.contains("permission denied") || e.contains("operation not permitted") || e.contains("access denied")
}

/// CtrlOps' error → message table, shortened.
pub fn friendly_error(stderr: &str, verb: &str, name: &str) -> String {
    let e = stderr.to_lowercase();
    let first = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("").chars().take(160).collect::<String>();
    if e.contains("not in the sudoers") || e.contains("may not run sudo") {
        format!("Couldn't {verb} \"{name}\": it needs root, and this login can't use sudo.")
    } else if is_denied(&e) {
        format!("Couldn't {verb} \"{name}\": permission denied.")
    } else if e.contains("read-only file system") {
        format!("Couldn't {verb} \"{name}\": this location is read-only.")
    } else if e.contains("device or resource busy") {
        format!("Couldn't {verb} \"{name}\": it's in use (a mount point or busy device).")
    } else if e.contains("file exists") || e.contains("already exists") || e.contains("directory not empty") {
        format!("\"{name}\" already exists. Choose a different name.")
    } else if e.contains("no space left") {
        format!("Couldn't {verb} \"{name}\": the disk is full.")
    } else if e.contains("no such file") {
        format!("\"{name}\" wasn't found. It may have been moved or deleted.")
    } else if e.contains("connection") && e.contains("lost") {
        format!("The connection was lost while trying to {verb} \"{name}\".")
    } else if first.is_empty() {
        format!("Couldn't {verb} \"{name}\".")
    } else {
        format!("Couldn't {verb} \"{name}\": {first}")
    }
}

/// "3m ago" for the last month, then "Mar 31, 2024".
pub fn fmt_time(mtime: i64, skew: i64) -> String {
    if mtime <= 0 {
        return "—".into();
    }
    let local = mtime - skew;
    let age = crate::store::now() - local;
    if age < 30 * 86400 {
        return crate::ui::ago(local);
    }
    jiff::Timestamp::from_second(local).map(|ts| ts.to_zoned(jiff::tz::TimeZone::system()).strftime("%b %-d, %Y").to_string()).unwrap_or_default()
}

/// Seconds one piece of a folder may take before the folder shows as slow.
pub const DU_LIMIT: u64 = 120;

/// Folder sizes, measured in parallel.
///
/// Each folder is split two levels down: one `find` pass sums everything
/// down to its sub-subfolders (the folder's own files, its subfolders' files)
/// and counts the sub-subfolders. Those go into one work queue that `xargs`
/// hands to `du -sxb`, 16 per run, on as many workers as the server has cores
/// (2 to 8), at low priority and with a time limit per run. So even one huge
/// tree (node_modules, .git/objects, …) is spread over every worker, without
/// starting a process per folder.
///
/// Output, streamed as work finishes: first
/// `__DIR__<TAB>pieces<TAB>own bytes<TAB>folder` for every folder (or
/// `__FAIL__<TAB>folder` if it can't be read), then plain `du` lines,
/// `bytes<TAB>folder/sub/subsub`. A folder is done once every piece has
/// reported; pieces still missing when the run ends took too long.
///
/// `du` counts a hard-linked file once per run, so a file hard-linked into
/// two pieces that land in different runs is counted twice. That's rare
/// (some backup tools, some package managers) and only makes a size read
/// high; correcting it would need a second full scan.
pub fn du_script(paths: &[String]) -> String {
    let args = paths.iter().map(|p| sh_quote(p)).collect::<Vec<_>>().join(" ");
    format!(
        r#"T=""; command -v timeout >/dev/null 2>&1 && T="timeout {DU_LIMIT}"
N=""; command -v nice >/dev/null 2>&1 && N="nice -n 10"
J=$(nproc 2>/dev/null || echo 4); [ "$J" -gt 8 ] && J=8; [ "$J" -lt 2 ] && J=2
ok() {{ [ -d "$1" ] && [ -r "$1" ] && [ -x "$1" ]; }}
for d in {args}; do
  if ! ok "$d"; then printf '__FAIL__\t%s\n' "$d"; continue; fi
  r=$(find "$d" -xdev -maxdepth 2 -printf '%d %y %s\n' 2>/dev/null | awk '$1==2 && $2=="d" {{n++; next}} {{s+=$3}} END {{printf "%d\t%.0f", n, s}}')
  printf '__DIR__\t%s\t%s\n' "$r" "$d"
done
for d in {args}; do ok "$d" && find "$d" -xdev -mindepth 2 -maxdepth 2 -type d -print0 2>/dev/null; done | xargs -0 -r -n 16 -P "$J" $N $T du -sxb -- 2>/dev/null
true"#
    )
}

#[derive(Debug, PartialEq)]
pub enum DuLine {
    /// A folder's subfolder count and the bytes of its own files.
    Dir { path: String, parts: usize, own: u64 },
    /// One piece's size, filed under the folder it belongs to.
    Part { path: String, bytes: u64 },
    Fail(String),
}

pub fn parse_du_line(l: &str) -> Option<DuLine> {
    let (tag, rest) = l.split_once('\t')?;
    Some(match tag {
        "__DIR__" => {
            let mut it = rest.splitn(3, '\t');
            let parts = it.next()?.trim().parse().ok()?;
            let own = it.next()?.trim().parse().ok()?;
            DuLine::Dir { path: it.next()?.to_owned(), parts, own }
        }
        "__FAIL__" => DuLine::Fail(rest.to_owned()),
        // Pieces sit two levels below the folder they belong to.
        n => DuLine::Part { path: parent(&parent(rest)), bytes: n.trim().parse().ok()? },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_find_output() {
        let out = "noise\n__RIGS_DF__/dev/sda1 154894188544 12725772288 142151639040 9% /\n__RIGS_LS__\nd\t4096\t1795960031.19\t700\tubuntu\tubuntu\td\t.gnupg\0\0l\t7\t1713791283.0\t777\troot\troot\td\tlib\0usr/lib\0f\t3\t1.0\t644\ta\tb\tf\tweird\tname\nx\0\0l\t1\t1.0\t777\troot\troot\tN\tgone\0nowhere\0";
        let l = parse_listing(out).unwrap();
        assert_eq!(l.entries.len(), 4);
        assert!(l.entries[0].is_dir && l.entries[0].mode == 0o700);
        assert_eq!(l.entries[1].link.as_deref(), Some("usr/lib"));
        assert!(l.entries[1].is_dir);
        assert_eq!(l.entries[2].name, "weird\tname\nx");
        assert!(l.entries[3].broken);
        assert_eq!(l.disk.unwrap().mount, "/");
    }

    #[test]
    fn du_lines() {
        assert_eq!(parse_du_line("__DIR__\t3\t8192\t/a\tb"), Some(DuLine::Dir { path: "/a\tb".into(), parts: 3, own: 8192 }));
        assert_eq!(parse_du_line("4096\t/a b/node_modules/react"), Some(DuLine::Part { path: "/a b".into(), bytes: 4096 }));
        assert_eq!(parse_du_line("__FAIL__\t/x"), Some(DuLine::Fail("/x".into())));
        assert_eq!(parse_du_line("du: cannot read"), None);
        assert!(du_script(&["/a b".into()]).contains("'/a b'"));
    }

    #[test]
    fn perms_and_paths() {
        assert_eq!(perm_string('d', 0o1777), "drwxrwxrwt");
        assert_eq!(perm_string('-', 0o4754), "-rwsr-xr--");
        assert_eq!(normalize("../x/./y//", "/home/u", "/home/u"), "/home/x/y");
        assert_eq!(normalize("~/a", "/", "/home/u"), "/home/u/a");
        assert_eq!(parent("/a/b"), "/a");
        assert_eq!(parent("/a"), "/");
        let taken: HashSet<String> = ["a copy.txt".to_string()].into_iter().collect();
        assert_eq!(unique_copy_name(&taken, "a.txt", false), "a copy 2.txt");
        assert_eq!(unique_copy_name(&taken, "x.tar.gz", false), "x copy.tar.gz");
        assert!(protected("/etc") && !protected("/etc/nginx") && protected("/proc/1"));
    }
}
