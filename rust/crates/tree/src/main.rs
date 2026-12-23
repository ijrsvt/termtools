//! tree: a directory tree printer. GNU-tree-compatible flags for the common cases,
//! plus: respects .gitignore by default, colors from the terminal palette,
//! Nerd Font icons (--icons), and GNU-style JSON (-J).
use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

use clap::{ArgAction, Parser};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;

#[derive(Parser, Debug, Default)]
#[command(name = "tree", version, about, disable_help_flag = true)]
struct Args {
    /// Directories to list (default: .)
    paths: Vec<PathBuf>,
    /// Show hidden files (and ignore nothing that's hidden)
    #[arg(short = 'a')]
    all: bool,
    /// Directories only
    #[arg(short = 'd')]
    dirs_only: bool,
    /// Max display depth
    #[arg(short = 'L', value_name = "LEVEL")]
    level: Option<usize>,
    /// Exclude names matching glob (repeatable, or a|b|c)
    #[arg(short = 'I', value_name = "PATTERN")]
    exclude: Vec<String>,
    /// List only files matching glob (dirs always shown; see --prune)
    #[arg(short = 'P', value_name = "PATTERN")]
    pattern: Vec<String>,
    /// Print the full path prefix for each entry
    #[arg(short = 'f')]
    full_path: bool,
    /// Print size in bytes
    #[arg(short = 's')]
    size: bool,
    /// Print size human-readable (4.2K)
    #[arg(short = 'h')]
    human: bool,
    /// Follow symlinks to directories
    #[arg(short = 'l')]
    follow: bool,
    /// Sort by modification time
    #[arg(short = 't')]
    sort_time: bool,
    /// Reverse sort order
    #[arg(short = 'r')]
    reverse: bool,
    /// Force color
    #[arg(short = 'C')]
    color: bool,
    /// No color
    #[arg(short = 'n')]
    no_color: bool,
    /// JSON output (GNU tree format)
    #[arg(short = 'J')]
    json: bool,
    /// List directories before files
    #[arg(long)]
    dirsfirst: bool,
    /// Omit the "N directories, M files" line
    #[arg(long)]
    noreport: bool,
    /// Drop directories that end up empty
    #[arg(long)]
    prune: bool,
    /// Don't respect .gitignore / .ignore files
    #[arg(long)]
    no_ignore: bool,
    /// Nerd Font icons
    #[arg(long)]
    icons: bool,
    /// Print help
    #[arg(long, action = ArgAction::Help)]
    help: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
    Link,
}

#[derive(Debug)]
struct Node {
    name: String,
    path: PathBuf,
    kind: Kind,
    exec: bool,
    size: u64,
    mtime: SystemTime,
    link: Option<(PathBuf, bool)>, // target, target exists
    link_is_dir: bool,
    children: Vec<usize>,
}

struct Tree {
    nodes: Vec<Node>,
}

#[derive(Default)]
struct Counts {
    dirs: usize,
    files: usize,
}

fn globset(pats: &[String]) -> Result<Option<GlobSet>, String> {
    let mut b = GlobSetBuilder::new();
    let mut any = false;
    for p in pats
        .iter()
        .flat_map(|p| p.split('|'))
        .filter(|p| !p.is_empty())
    {
        b.add(Glob::new(p).map_err(|e| format!("bad pattern {p:?}: {e}"))?);
        any = true;
    }
    if !any {
        return Ok(None);
    }
    b.build().map(Some).map_err(|e| e.to_string())
}

fn node_for(path: &Path, name: String, follow: bool) -> io::Result<Node> {
    let lmeta = fs::symlink_metadata(path)?;
    let is_link = lmeta.file_type().is_symlink();
    let meta = if is_link {
        fs::metadata(path).ok()
    } else {
        Some(lmeta.clone())
    };
    let link = if is_link {
        Some((fs::read_link(path).unwrap_or_default(), meta.is_some()))
    } else {
        None
    };
    let link_is_dir = is_link && meta.as_ref().is_some_and(|m| m.is_dir());
    let kind = if is_link && !(follow && link_is_dir) {
        Kind::Link
    } else if meta.as_ref().is_some_and(|m| m.is_dir()) {
        Kind::Dir
    } else {
        Kind::File
    };
    let m = meta.as_ref().unwrap_or(&lmeta);
    Ok(Node {
        name,
        path: path.to_path_buf(),
        kind,
        exec: kind == Kind::File && m.permissions().mode() & 0o111 != 0,
        size: m.len(),
        mtime: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        link,
        link_is_dir,
        children: vec![],
    })
}

impl Tree {
    fn build(root: &Path, a: &Args, errs: &mut Vec<String>) -> Result<Tree, String> {
        let exclude = globset(&a.exclude)?;
        let pattern = globset(&a.pattern)?;
        let gi = !a.no_ignore;
        let mut wb = WalkBuilder::new(root);
        wb.hidden(!a.all)
            .git_ignore(gi)
            .git_global(gi)
            .git_exclude(gi)
            .ignore(gi)
            .parents(gi)
            .follow_links(a.follow)
            .max_depth(a.level);
        let dirs_only = a.dirs_only;
        let ex = exclude.clone();
        wb.filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name();
            if gi && name == ".git" {
                return false;
            }
            if ex.as_ref().is_some_and(|g| g.is_match(name)) {
                return false;
            }
            if dirs_only {
                let is_dir = e.file_type().is_some_and(|t| t.is_dir())
                    || (e.path_is_symlink() && e.path().is_dir());
                return is_dir;
            }
            true
        });

        let mut nodes: Vec<Node> = Vec::new();
        let mut index: HashMap<PathBuf, usize> = HashMap::new();
        for r in wb.build() {
            let e = match r {
                Ok(e) => e,
                Err(err) => {
                    errs.push(err.to_string());
                    continue;
                }
            };
            let path = e.path().to_path_buf();
            let name = if e.depth() == 0 {
                root.display().to_string()
            } else {
                e.file_name().to_string_lossy().into_owned()
            };
            let node = match node_for(&path, name, a.follow) {
                Ok(n) => n,
                Err(err) => {
                    errs.push(format!("{}: {err}", path.display()));
                    continue;
                }
            };
            if e.depth() > 0
                && node.kind != Kind::Dir
                && let Some(p) = &pattern
                && !p.is_match(e.file_name())
            {
                continue;
            }
            let i = nodes.len();
            if e.depth() > 0 {
                if let Some(&pi) = path.parent().and_then(|p| index.get(p)) {
                    nodes[pi].children.push(i);
                } else {
                    continue;
                }
            }
            if node.kind == Kind::Dir {
                index.insert(path, i);
            }
            nodes.push(node);
        }
        if nodes.is_empty() {
            return Err(format!("{} [error opening dir]", root.display()));
        }
        let mut t = Tree { nodes };
        if a.prune {
            t.prune(0);
        }
        t.sort(0, a);
        Ok(t)
    }

    /// Remove directories with nothing (transitively) inside. Returns true if idx is non-empty.
    fn prune(&mut self, idx: usize) -> bool {
        let kids = std::mem::take(&mut self.nodes[idx].children);
        let kept: Vec<usize> = kids
            .into_iter()
            .filter(|&c| self.nodes[c].kind != Kind::Dir || self.prune(c))
            .collect();
        let nonempty = !kept.is_empty();
        self.nodes[idx].children = kept;
        nonempty
    }

    fn sort(&mut self, idx: usize, a: &Args) {
        let mut kids = std::mem::take(&mut self.nodes[idx].children);
        let n = &self.nodes;
        kids.sort_by(|&x, &y| {
            let (x, y) = (&n[x], &n[y]);
            let df = if a.dirsfirst {
                (y.kind == Kind::Dir || y.link_is_dir).cmp(&(x.kind == Kind::Dir || x.link_is_dir))
            } else {
                std::cmp::Ordering::Equal
            };
            let key = if a.sort_time {
                x.mtime.cmp(&y.mtime)
            } else {
                natural_key(&x.name).cmp(&natural_key(&y.name))
            };
            let key = if a.reverse { key.reverse() } else { key };
            df.then(key)
        });
        for &c in &kids {
            if self.nodes[c].kind == Kind::Dir {
                self.sort(c, a);
            }
        }
        self.nodes[idx].children = kids;
    }
}

/// Case-insensitive, leading-dot-insensitive, digits compared numerically ("f2" < "f10").
fn natural_key(s: &str) -> Vec<(u8, u64, String)> {
    let s = s.trim_start_matches('.').to_lowercase();
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            let mut num = String::new();
            while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                num.push(d);
                chars.next();
            }
            out.push((0, num.parse().unwrap_or(u64::MAX), String::new()));
        } else {
            let mut txt = String::new();
            while let Some(&d) = chars.peek().filter(|d| !d.is_ascii_digit()) {
                txt.push(d);
                chars.next();
            }
            out.push((1, 0, txt));
        }
    }
    out
}

fn human(n: u64) -> String {
    const U: [&str; 6] = ["", "K", "M", "G", "T", "P"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}")
    } else if v < 10.0 {
        format!("{v:.1}{}", U[i])
    } else {
        format!("{v:.0}{}", U[i])
    }
}

fn icon(n: &Node) -> &'static str {
    if n.kind == Kind::Dir || n.link_is_dir {
        return match n.name.as_str() {
            ".git" => "\u{e5fb}",
            "node_modules" => "\u{e5fa}",
            _ => "\u{f07b}",
        };
    }
    let ext = n
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match (n.name.as_str(), ext.as_str()) {
        ("Makefile" | "justfile", _) => "\u{e779}",
        ("Dockerfile", _) => "\u{f308}",
        ("LICENSE", _) => "\u{f02d}",
        (_, "rs") => "\u{e7a8}",
        (_, "go") => "\u{e627}",
        (_, "py") => "\u{e606}",
        (_, "js" | "mjs" | "cjs") => "\u{e74e}",
        (_, "ts" | "tsx") => "\u{e628}",
        (_, "lua") => "\u{e620}",
        (_, "md") => "\u{e609}",
        (_, "json") => "\u{e60b}",
        (_, "toml" | "yaml" | "yml" | "ini" | "conf") => "\u{e615}",
        (_, "sh" | "zsh" | "bash" | "fish") => "\u{f489}",
        (_, "lock") => "\u{f023}",
        (_, "zip" | "gz" | "tar" | "xz" | "zst" | "7z") => "\u{f410}",
        (_, "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg") => "\u{f1c5}",
        (_, "html" | "htm") => "\u{e736}",
        (_, "css") => "\u{e749}",
        (_, "c" | "h") => "\u{e61e}",
        (_, "cpp" | "cc" | "hpp") => "\u{e61d}",
        (_, "pem" | "key" | "pub" | "crt") => "\u{f084}",
        _ if n.exec => "\u{f489}",
        _ => "\u{f15b}",
    }
}

struct Style {
    color: bool,
}

impl Style {
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn name(&self, n: &Node, shown: &str) -> String {
        let code = match (n.kind, &n.link) {
            (Kind::Dir, _) => "1;34",
            (Kind::Link, Some((_, false))) => "1;31",
            (Kind::Link, _) => "36",
            (Kind::File, _) if n.exec => "1;32",
            _ if n.name.starts_with('.') => "2",
            _ => "",
        };
        if code.is_empty() {
            shown.to_string()
        } else {
            self.paint(code, shown)
        }
    }
}

fn label(t: &Tree, i: usize, a: &Args, st: &Style) -> String {
    let n = &t.nodes[i];
    let mut s = String::new();
    if a.size || a.human {
        let sz = if a.human {
            format!("{:>5}", human(n.size))
        } else {
            format!("{:>11}", n.size)
        };
        s.push_str(&st.paint("33", &format!("[{sz}]")));
        s.push(' ');
    }
    if a.icons {
        s.push_str(&st.name(n, icon(n)));
        s.push(' ');
    }
    let shown = if a.full_path {
        n.path.display().to_string()
    } else {
        n.name.clone()
    };
    s.push_str(&st.name(n, &shown));
    if let Some((target, ok)) = &n.link {
        let tgt = target.display().to_string();
        s.push_str(&st.paint("2", " -> "));
        s.push_str(&if *ok {
            st.paint("36", &tgt)
        } else {
            st.paint("31", &tgt)
        });
    }
    s
}

fn render(
    t: &Tree,
    i: usize,
    prefix: &str,
    a: &Args,
    st: &Style,
    c: &mut Counts,
    out: &mut impl Write,
) -> io::Result<()> {
    let kids = &t.nodes[i].children;
    for (k, &ch) in kids.iter().enumerate() {
        let last = k + 1 == kids.len();
        let branch = if last { "└── " } else { "├── " };
        writeln!(
            out,
            "{}{}",
            st.paint("90", &format!("{prefix}{branch}")),
            label(t, ch, a, st)
        )?;
        match t.nodes[ch].kind {
            Kind::Dir => {
                c.dirs += 1;
                render(
                    t,
                    ch,
                    &format!("{prefix}{}", if last { "    " } else { "│   " }),
                    a,
                    st,
                    c,
                    out,
                )?;
            }
            _ if t.nodes[ch].link_is_dir => c.dirs += 1,
            _ => c.files += 1,
        }
    }
    Ok(())
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for ch in s.chars() {
        match ch {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn json(t: &Tree, i: usize, a: &Args, c: &mut Counts, top: bool) -> String {
    let n = &t.nodes[i];
    let ty = match n.kind {
        Kind::Dir => "directory",
        Kind::Link => "link",
        Kind::File => "file",
    };
    let name = if a.full_path || top {
        n.path.display().to_string()
    } else {
        n.name.clone()
    };
    let mut s = format!("{{\"type\":\"{ty}\",\"name\":{}", json_str(&name));
    if let Some((target, _)) = &n.link {
        s.push_str(&format!(
            ",\"target\":{}",
            json_str(&target.display().to_string())
        ));
    }
    if a.size || a.human {
        s.push_str(&format!(",\"size\":{}", n.size));
    }
    if n.kind == Kind::Dir {
        let kids: Vec<String> = n
            .children
            .iter()
            .map(|&ch| {
                match t.nodes[ch].kind {
                    Kind::Dir => c.dirs += 1,
                    _ if t.nodes[ch].link_is_dir => c.dirs += 1,
                    _ => c.files += 1,
                }
                json(t, ch, a, c, false)
            })
            .collect();
        s.push_str(&format!(",\"contents\":[{}]", kids.join(",")));
    }
    s.push('}');
    s
}

fn run(a: &Args, out: &mut impl Write, err: &mut impl Write, tty: bool) -> io::Result<u8> {
    let color =
        !a.no_color && !a.json && (a.color || (tty && std::env::var_os("NO_COLOR").is_none()));
    let st = Style { color };
    let paths = if a.paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        a.paths.clone()
    };
    let mut c = Counts::default();
    let mut rc = 0;
    let mut docs = Vec::new();
    for p in &paths {
        let mut errs = Vec::new();
        match Tree::build(p, a, &mut errs) {
            Ok(t) => {
                if a.json {
                    docs.push(json(&t, 0, a, &mut c, true));
                } else {
                    writeln!(out, "{}", st.name(&t.nodes[0], &t.nodes[0].name))?;
                    render(&t, 0, "", a, &st, &mut c, out)?;
                }
            }
            Err(e) => {
                if a.json {
                    docs.push(format!(
                        "{{\"type\":\"error\",\"name\":{},\"error\":\"error opening dir\"}}",
                        json_str(&p.display().to_string())
                    ));
                } else {
                    writeln!(out, "{e}")?;
                }
                rc = 2;
            }
        }
        for e in errs {
            writeln!(err, "tree: {e}")?;
        }
    }
    if a.json {
        if !a.noreport {
            docs.push(format!(
                "{{\"type\":\"report\",\"directories\":{},\"files\":{}}}",
                c.dirs, c.files
            ));
        }
        writeln!(out, "[{}]", docs.join(",\n "))?;
    } else if !a.noreport {
        let d = if c.dirs == 1 {
            "directory"
        } else {
            "directories"
        };
        let f = if c.files == 1 { "file" } else { "files" };
        if a.dirs_only {
            writeln!(out, "\n{} {d}", c.dirs)?;
        } else {
            writeln!(out, "\n{} {d}, {} {f}", c.dirs, c.files)?;
        }
    }
    Ok(rc)
}

fn main() -> ExitCode {
    let a = Args::parse();
    let stdout = io::stdout();
    let tty = stdout.is_terminal();
    let mut out = io::BufWriter::new(stdout.lock());
    match run(&a, &mut out, &mut io::stderr(), tty) {
        Ok(rc) => {
            let _ = out.flush();
            ExitCode::from(rc)
        }
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS, // `tree | head`
        Err(e) => {
            eprintln!("tree: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tree-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for p in [
            "src/main.rs",
            "src/lib.rs",
            "src/util/a10.rs",
            "src/util/a2.rs",
            "target/debug/x",
            "README.md",
            ".hidden",
            "empty/.keep",
        ] {
            let f = d.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(&f, "hi").unwrap();
        }
        fs::create_dir_all(d.join("void")).unwrap();
        fs::write(d.join(".ignore"), "target/\n").unwrap(); // .ignore works outside git repos
        std::os::unix::fs::symlink("README.md", d.join("readme-link")).unwrap();
        d
    }

    fn run_str(a: Args) -> String {
        let mut out = Vec::new();
        run(&a, &mut out, &mut Vec::new(), false).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn default_listing() {
        let d = fixture("default");
        let got = run_str(Args {
            paths: vec![d.clone()],
            ..Default::default()
        });
        let want = format!(
            "{}\n├── empty\n├── readme-link -> README.md\n├── README.md\n├── src\n│   ├── lib.rs\n│   ├── main.rs\n│   └── util\n│       ├── a2.rs\n│       └── a10.rs\n└── void\n\n4 directories, 6 files\n",
            d.display()
        );
        assert_eq!(got, want);
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn flags() {
        let d = fixture("flags");
        let l1 = run_str(Args {
            paths: vec![d.clone()],
            level: Some(1),
            dirsfirst: true,
            noreport: true,
            ..Default::default()
        });
        assert!(
            l1.contains(
                "├── empty\n├── src\n├── void\n├── readme-link -> README.md\n└── README.md"
            ),
            "{l1}"
        );
        assert!(!l1.contains("main.rs"));

        let all = run_str(Args {
            paths: vec![d.clone()],
            all: true,
            no_ignore: true,
            ..Default::default()
        });
        assert!(all.contains(".hidden") && all.contains("target"), "{all}");

        let dirs = run_str(Args {
            paths: vec![d.clone()],
            dirs_only: true,
            ..Default::default()
        });
        assert!(
            dirs.ends_with("\n4 directories\n") && !dirs.contains("README"),
            "{dirs}"
        );

        let pruned = run_str(Args {
            paths: vec![d.clone()],
            pattern: vec!["*.rs".into()],
            prune: true,
            noreport: true,
            ..Default::default()
        });
        assert!(
            !pruned.contains("void") && !pruned.contains("empty") && pruned.contains("a10.rs"),
            "{pruned}"
        );

        let ex = run_str(Args {
            paths: vec![d.clone()],
            exclude: vec!["util|README*".into()],
            ..Default::default()
        });
        assert!(!ex.contains("util") && !ex.contains("── README.md"), "{ex}");

        let j = run_str(Args {
            paths: vec![d.clone()],
            json: true,
            level: Some(1),
            ..Default::default()
        });
        assert!(
            j.starts_with("[{\"type\":\"directory\"")
                && j.contains("{\"type\":\"report\",\"directories\":3,\"files\":2}"),
            "{j}"
        );
        fs::remove_dir_all(d).ok();
    }

    #[test]
    fn helpers() {
        assert_eq!(human(1023), "1023");
        assert_eq!(human(4300), "4.2K");
        assert_eq!(human(50 * 1024 * 1024), "50M");
        assert!(natural_key("f2") < natural_key("f10"));
        assert_eq!(json_str("a\"b\n"), "\"a\\\"b\\n\"");
    }
}
