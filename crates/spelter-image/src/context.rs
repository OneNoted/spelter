use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use regex::Regex;
use spelter::{Error, Result, ResultExt, bail};

const DOCKERFILE: &str = "Dockerfile";

/// What an engine may see of a directory with a Dockerfile: every file and
/// link its [ignore file](https://docs.docker.com/build/concepts/context/#dockerignore-files) leaves in, and those two files themselves. An empty
/// directory is not part of it. As in Git, a file can be run or it cannot, and
/// no other permission counts: the rest differs between two clones.
pub struct Context {
    root: PathBuf,
    /// Those two files, which an engine reads even through a link.
    own: Vec<&'static str>,
    paths: Vec<String>,
    /// Which of the two the ignore file names: a build uses them, and cannot
    /// copy them.
    pub(crate) hidden: Vec<String>,
}

impl Context {
    /// `ours` is where Spelter keeps its own files, which no build sees, and
    /// neither does it see a `.spelter`: a reload in local development keeps
    /// them in a place of its own beside that one.
    pub fn read(root: &Path, ours: &Path) -> Result<Self> {
        if !root.join(DOCKERFILE).is_file() {
            return Err(Error::invalid(format!(
                "there is no Dockerfile in {}",
                root.display()
            )));
        }
        let ignore = ["Dockerfile.dockerignore", ".dockerignore"];
        let ignore = ignore.into_iter().find(|name| root.join(name).is_file());
        let rules = match ignore {
            Some(name) => Rules::parse(&fs::read_to_string(root.join(name))?)
                .with_context(|| format!("reading {}", root.join(name).display()))?,
            None => Rules::default(),
        };
        let own: Vec<_> = [DOCKERFILE].into_iter().chain(ignore).collect();
        let ours = ours.canonicalize().ok();
        let mut paths = Vec::new();
        let mut hidden = Vec::new();
        let mut directories = vec![String::new()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(root.join(&directory))? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_str().ok_or_else(|| {
                    Error::invalid(format!("the path {} is not UTF-8", entry.path().display()))
                })?;
                let path = match directory.as_str() {
                    "" => name.to_owned(),
                    directory => format!("{directory}/{name}"),
                };
                let ignored = rules.ignore(&path);
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    let ours = name == ".spelter"
                        || ours.is_some() && entry.path().canonicalize().ok() == ours;
                    if !ours && (!ignored || rules.exceptions()) {
                        directories.push(path);
                    }
                } else if !ignored || own.contains(&&*path) {
                    if !kind.is_file() && !kind.is_symlink() {
                        return Err(Error::invalid(format!(
                            "{} is neither a file, a directory nor a link, so no image can hold it. Name it in .dockerignore",
                            entry.path().display()
                        )));
                    }
                    if ignored {
                        hidden.push(path.clone());
                    }
                    paths.push(path);
                }
            }
        }
        paths.sort();
        hidden.sort();
        Ok(Context {
            root: root.to_owned(),
            own,
            paths,
            hidden,
        })
    }

    /// Of every path, what it holds, and whether it can be run.
    pub fn digest(&self) -> Result<String> {
        self.walk(None)
    }

    /// Copies all of it, and nothing else, into the directory `into`, and gives
    /// the digest of what it wrote.
    pub fn copy(&self, into: &Path) -> Result<String> {
        self.walk(Some(into))
    }

    fn walk(&self, into: Option<&Path>) -> Result<String> {
        let mut all = Hashed::new(std::io::sink());
        for path in &self.paths {
            let from = self.root.join(path);
            let to = into.map(|into| into.join(path));
            if let (Some(into), Some(directory)) = (into, Path::new(path).parent())
                && !into.join(directory).is_dir()
            {
                fs::create_dir_all(into.join(directory))?;
                for made in directory.ancestors() {
                    fs::set_permissions(into.join(made), fs::Permissions::from_mode(0o755))?;
                }
            }
            let link = fs::read_link(&from)
                .ok()
                .filter(|_| !self.own.contains(&&**path));
            let (kind, digest) = if let Some(link) = link {
                if let Some(to) = &to {
                    std::os::unix::fs::symlink(&link, to)?;
                }
                let mut hashed = Hashed::new(std::io::sink());
                hashed.write_all(link.as_os_str().as_encoded_bytes())?;
                (b"l", hashed.digest())
            } else {
                let mut file = fs::File::open(&from)?;
                let meta = file.metadata()?;
                let written: Box<dyn Write> = match &to {
                    Some(to) => Box::new(fs::File::create(to)?),
                    None => Box::new(std::io::sink()),
                };
                let mut hashed = Hashed::new(written);
                std::io::copy(&mut file, &mut hashed)?;
                let runs = meta.permissions().mode() & 0o111 != 0;
                if let Some(to) = &to {
                    fs::File::open(to)?.set_modified(meta.modified()?)?;
                    let mode = if runs { 0o755 } else { 0o644 };
                    fs::set_permissions(to, fs::Permissions::from_mode(mode))?;
                }
                (if runs { b"x" } else { b"f" }, hashed.digest())
            };
            all.write_all(kind)?;
            all.write_all(digest.as_bytes())?;
            all.write_all(path.as_bytes())?;
            all.write_all(b"\0")?;
        }
        Ok(all.digest())
    }
}

/// Counts and hashes what goes through it.
pub(crate) struct Hashed<W> {
    to: W,
    hash: ring::digest::Context,
    pub(crate) size: usize,
}

impl<W> Hashed<W> {
    pub(crate) fn new(to: W) -> Self {
        let hash = ring::digest::Context::new(&ring::digest::SHA256);
        Hashed { to, hash, size: 0 }
    }

    pub(crate) fn digest(self) -> String {
        let digest = self.hash.finish();
        digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

impl<W: Write> Write for Hashed<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.to.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.size += written;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.to.flush()
    }
}

/// The patterns of an ignore file, read and matched [as Docker does](https://github.com/moby/patternmatcher/blob/v0.6.0/patternmatcher.go).
#[derive(Default)]
struct Rules(Vec<(bool, Regex)>);

impl Rules {
    fn parse(text: &str) -> Result<Self> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut rules = Vec::new();
        for line in text.lines().filter(|line| !line.starts_with('#')) {
            let line = line.trim();
            let (exception, pattern) = match line.strip_prefix('!') {
                Some(pattern) => (true, pattern.trim()),
                None => (false, line),
            };
            match (pattern, exception) {
                ("", false) => {}
                (all, true) if all.trim_matches('/').is_empty() => {
                    bail!("the exception {line:?} names nothing")
                }
                _ => rules.push((exception, translate(&clean(pattern))?)),
            }
        }
        Ok(Rules(rules))
    }

    fn exceptions(&self) -> bool {
        self.0.iter().any(|(exception, _)| *exception)
    }

    fn ignore(&self, path: &str) -> bool {
        let parents = path.match_indices('/').map(|(at, _)| &path[..at]);
        let paths: Vec<_> = parents.chain([path]).collect();
        self.0.iter().fold(false, |ignored, (exception, pattern)| {
            let decides = *exception == ignored && paths.iter().any(|path| pattern.is_match(path));
            if decides { !exception } else { ignored }
        })
    }
}

/// Go's [`filepath.Clean`](https://pkg.go.dev/path/filepath#Clean), without a slash in front.
pub(crate) fn clean(pattern: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in pattern.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => drop(parts.pop()),
            ".." if pattern.starts_with('/') => {}
            part => parts.push(part),
        }
    }
    match parts.is_empty() {
        true => ".".to_owned(),
        false => parts.join("/"),
    }
}

/// Takes one character of a class, which has to be there, and may be escaped.
fn member(rest: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    let member = match rest.next()? {
        '-' | ']' => return None,
        '\\' => rest.next()?,
        member => member,
    };
    rest.peek()?;
    Some(regex::escape(&member.to_string()))
}

fn translate(pattern: &str) -> Result<Regex> {
    let broken = || Error::invalid(format!("the pattern {pattern:?} cannot be read"));
    let mut expression = String::from("^");
    let mut rest = pattern.chars().peekable();
    // Docker takes `**` and a plain ending for any path with that ending.
    let ending = pattern.strip_prefix("**");
    if ending
        .is_some_and(|ending| !ending.starts_with('/') && !ending.contains(['*', '?', '[', '\\']))
    {
        expression += ".*";
        rest.nth(1);
    }
    while let Some(next) = rest.next() {
        match next {
            '*' if rest.next_if_eq(&'*').is_some() => {
                rest.next_if_eq(&'/');
                expression += match rest.peek() {
                    Some(_) => "(.*/)?",
                    None => ".*",
                };
            }
            '*' => expression += "[^/]*",
            '?' => expression += "[^/]",
            '[' => {
                expression.push('[');
                if rest.next_if_eq(&'^').is_some() {
                    expression.push('^');
                }
                loop {
                    expression += &member(&mut rest).ok_or_else(broken)?;
                    if rest.next_if_eq(&'-').is_some() {
                        expression.push('-');
                        expression += &member(&mut rest).ok_or_else(broken)?;
                    }
                    if rest.next_if_eq(&']').is_some() {
                        break;
                    }
                }
                expression.push(']');
            }
            '\\' => {
                let next = rest.next().ok_or_else(broken)?;
                expression += &regex::escape(&next.to_string());
            }
            next => expression += &regex::escape(&next.to_string()),
        }
    }
    expression.push('$');
    Regex::new(&expression).map_err(|_| broken())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases of [moby's own test](https://github.com/moby/patternmatcher/blob/v0.6.0/patternmatcher_test.go), but for paths that end in a slash.
    const MOBY: &[(&str, &str, bool)] = &[
        ("**", "file", true),
        ("**/", "file", true),
        ("**", "dir/file", true),
        ("**/", "dir/file", true),
        ("**/**", "dir/file", true),
        ("dir/**", "dir/file", true),
        ("dir/**", "dir/dir2/file", true),
        ("**/dir", "dir", true),
        ("**/dir", "dir/file", true),
        ("**/dir2/*", "dir/dir2/file", true),
        ("**/dir2/**", "dir/dir2/dir3/file", true),
        ("**file", "file", true),
        ("**file", "dir/file", true),
        ("**/file", "dir/file", true),
        ("**file", "dir/dir/file", true),
        ("**/file", "dir/dir/file", true),
        ("**/file*", "dir/dir/file", true),
        ("**/file*", "dir/dir/file.txt", true),
        ("**/file*txt", "dir/dir/file.txt", true),
        ("**/file*.txt", "dir/dir/file.txt", true),
        ("**/file*.txt*", "dir/dir/file.txt", true),
        ("**/**/*.txt", "dir/dir/file.txt", true),
        ("**/**/*.txt2", "dir/dir/file.txt", false),
        ("**/*.txt", "file.txt", true),
        ("**/**/*.txt", "file.txt", true),
        ("a**/*.txt", "a/file.txt", true),
        ("a**/*.txt", "a/dir/file.txt", true),
        ("a**/*.txt", "a/dir/dir/file.txt", true),
        ("a/*.txt", "a/dir/file.txt", false),
        ("a/*.txt", "a/file.txt", true),
        ("a/*.txt**", "a/file.txt", true),
        ("a[b-d]e", "ae", false),
        ("a[b-d]e", "ace", true),
        ("a[b-d]e", "aae", false),
        ("a[^b-d]e", "aze", true),
        (".*", ".foo", true),
        (".*", "foo", false),
        ("abc.def", "abcdef", false),
        ("abc.def", "abc.def", true),
        ("abc.def", "abcZdef", false),
        ("abc?def", "abcZdef", true),
        ("abc?def", "abcdef", false),
        ("a\\\\", "a\\", true),
        ("**/foo/bar", "foo/bar", true),
        ("**/foo/bar", "dir/foo/bar", true),
        ("**/foo/bar", "dir/dir2/foo/bar", true),
        ("abc/**", "abc", false),
        ("abc/**", "abc/def", true),
        ("abc/**", "abc/def/ghi", true),
        ("**/.foo", ".foo", true),
        ("**/.foo", "bar.foo", false),
        ("a(b)c/def", "a(b)c/def", true),
        ("a(b)c/def", "a(b)c/xyz", false),
        ("a.|)$(}+{bc", "a.|)$(}+{bc", true),
        (
            "dist/proxy.py-2.4.0rc3.dev36+g08acad9-py3-none-any.whl",
            "dist/proxy.py-2.4.0rc3.dev36+g08acad9-py3-none-any.whl",
            true,
        ),
        (
            "dist/*.whl",
            "dist/proxy.py-2.4.0rc3.dev36+g08acad9-py3-none-any.whl",
            true,
        ),
        ("abc", "abc", true),
        ("*", "abc", true),
        ("*c", "abc", true),
        ("a*", "a", true),
        ("a*", "abc", true),
        ("a*", "ab/c", true),
        ("a*/b", "abc/b", true),
        ("a*/b", "a/c/b", false),
        ("a*b*c*d*e*/f", "axbxcxdxe/f", true),
        ("a*b*c*d*e*/f", "axbxcxdxexxx/f", true),
        ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", false),
        ("a*b*c*d*e*/f", "axbxcxdxexxx/fff", false),
        ("a*b?c*x", "abxbbxdbxebxczzx", true),
        ("a*b?c*x", "abxbbxdbxebxczzy", false),
        ("ab[c]", "abc", true),
        ("ab[b-d]", "abc", true),
        ("ab[e-g]", "abc", false),
        ("ab[^c]", "abc", false),
        ("ab[^b-d]", "abc", false),
        ("ab[^e-g]", "abc", true),
        ("a\\*b", "a*b", true),
        ("a\\*b", "ab", false),
        ("a?b", "a☺b", true),
        ("a[^a]b", "a☺b", true),
        ("a???b", "a☺b", false),
        ("a[^a][^a][^a]b", "a☺b", false),
        ("[a-ζ]*", "α", true),
        ("*[a-ζ]", "A", false),
        ("a?b", "a/b", false),
        ("a*b", "a/b", false),
        ("[\\]a]", "]", true),
        ("[\\-]", "-", true),
        ("[x\\-]", "x", true),
        ("[x\\-]", "-", true),
        ("[x\\-]", "z", false),
        ("[\\-x]", "x", true),
        ("[\\-x]", "-", true),
        ("[\\-x]", "a", false),
        ("*x", "xxx", true),
        ("**\n!util/docker/web", "util/docker/web/foo", false),
        (
            "**\n!util/docker/web\nutil/docker/web/foo",
            "util/docker/web/foo",
            true,
        ),
        (
            "**\n!dist/*.whl",
            "dist/proxy.py-2.4.0rc3.dev36+g08acad9-py3-none-any.whl",
            false,
        ),
    ];

    const MOBY_REFUSES: &[&str] = &[
        "[]a]", "[-]", "[x-]", "[-x]", "\\", "[a-b-c]", "[", "[^", "[^bc", "a[",
    ];

    #[test]
    fn an_ignore_file_means_what_it_means_to_docker() {
        for (rules, path, ignored) in [
            ("node_modules", "node_modules/a/b.js", true),
            ("node_modules", "web/node_modules/b.js", false),
            ("**/node_modules", "web/node_modules/b.js", true),
            ("/.env", ".env", true),
            ("*.env", "keys/a.env", false),
            ("**.key", "keys/tls.key", true),
            ("**.key", "tls.key", true),
            ("\\[a.txt", "[a.txt", true),
            ("\\[a.txt", "[aXtxt", false),
            ("./logs/", "logs/x", true),
            ("../foo", "foo", false),
            ("/../foo", "foo", true),
            ("# note\n\n*", "any/thing", true),
            ("*\n!src", "src/main.rs", false),
            ("*\n!src\nsrc/*.key", "src/tls.key", true),
            ("!src\n*", "src/main.rs", true),
            ("*\n!.", "a", true),
            ("/", "a", false),
        ]
        .iter()
        .chain(MOBY)
        {
            let read = Rules::parse(rules).unwrap();
            assert_eq!(read.ignore(path), *ignored, "{rules:?} and {path}");
        }
        for broken in ["!", "!/", "foo\\ "].iter().chain(MOBY_REFUSES) {
            assert!(Rules::parse(broken).is_err(), "{broken:?}");
        }
    }

    #[test]
    fn only_what_the_build_sees_counts_and_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let ours = dir.path().join("src/.ours");
        let read = || Context::read(dir.path(), &ours);
        let digest = || read().unwrap().digest().unwrap();
        let missing = read().err().unwrap().to_string();
        assert!(
            missing.starts_with("there is no Dockerfile in "),
            "{missing}"
        );
        write("Dockerfile", "FROM scratch\nCOPY . /");
        write(".dockerignore", "*\n!src\n");
        write("src/run.sh", "echo one");
        write(".env", "KEY=canary");
        std::os::unix::fs::symlink("run.sh", dir.path().join("src/link")).unwrap();
        let first = digest();
        write(".env", "KEY=other");
        write("notes/a", "unseen");
        write("src/.ours/state.json", "ours");
        write("src/.spelter/local/values", "ours");
        fs::create_dir(dir.path().join("src/empty")).unwrap();
        let script = dir.path().join("src/run.sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(digest(), first);

        let into = tempfile::tempdir().unwrap();
        let copied = read().unwrap().copy(into.path());
        assert_eq!(copied.unwrap(), first);
        let mode = |path: &str| {
            fs::metadata(into.path().join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!((mode("src/run.sh"), mode("src")), (0o644, 0o755));
        let seen = Context::read(into.path(), &ours).unwrap();
        assert_eq!(
            seen.paths,
            [".dockerignore", "Dockerfile", "src/link", "src/run.sh"]
        );
        assert!(!into.path().join(".env").exists() && !into.path().join("notes").exists());

        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let runs = digest();
        write("Dockerfile", "FROM scratch");
        let all = [first, runs, digest()];
        assert!(all[0] != all[1] && all[1] != all[2]);
    }

    #[test]
    fn a_dockerfile_that_is_a_link_counts_for_what_it_names() {
        let parent = tempfile::tempdir().unwrap();
        let (dir, into) = (parent.path().join("server"), parent.path().join("copy"));
        fs::create_dir(&dir).unwrap();
        fs::write(parent.path().join("shared"), "FROM scratch").unwrap();
        fs::write(parent.path().join("ignore"), "notes\nDockerfile").unwrap();
        for (link, to) in [
            ("Dockerfile", "../shared"),
            (".dockerignore", "../ignore"),
            ("other", "../shared"),
        ] {
            std::os::unix::fs::symlink(to, dir.join(link)).unwrap();
        }
        let context = Context::read(&dir, parent.path()).unwrap();
        assert_eq!(context.hidden, ["Dockerfile"]);
        let before = context.digest().unwrap();
        assert_eq!(context.copy(&into).unwrap(), before);
        let copied = fs::symlink_metadata(into.join("Dockerfile")).unwrap();
        assert!(copied.is_file());
        assert_eq!(
            fs::read_link(into.join("other")).unwrap(),
            Path::new("../shared")
        );
        fs::write(parent.path().join("shared"), "FROM busybox").unwrap();
        assert_ne!(context.digest().unwrap(), before);
    }
}
