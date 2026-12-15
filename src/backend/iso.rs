//! A disk target's installer ISO, kept in the cache under its own file name.
//!
//! The ISO targets.toml pins (`iso_url`, `iso_sha256`) comes first, and its sha256 must
//! match exactly. Some distros prune old ISOs (Gentoo keeps its weekly builds a few
//! weeks): when the pinned URL answers that the file is gone (HTTP 404 or 410; any other
//! failure stops the build) and the target names `iso_latest`, the distro's pointer to its
//! current ISO, that ISO is used instead, checked against the sha256 the distro publishes
//! next to it (`<iso>.sha256`). Both files and the ISO come over https only, from the
//! pointer's own directory. The build log says which ISO and which checksum were used.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use super::sealed::on_path;
use crate::interrupt;
use crate::targets::DiskSpec;

/// curl's exit code when the server answered with an HTTP error (`-f`), such as 404.
const CURL_HTTP_ERROR: i32 = 22;

/// The HTTP statuses that say a file is gone for good, not just unavailable now.
const GONE: [&str; 2] = ["404", "410"];

/// curl's options that refuse anything but https, on redirects too.
const HTTPS_ONLY: [&str; 4] = ["--proto", "=https", "--proto-redir", "=https"];

/// curl's limit on connecting: 30 s.
const CONNECT_LIMIT: [&str; 2] = ["--connect-timeout", "30"];

/// curl's options that fail a stalled small transfer: no connection in 30 s, or under
/// 1 KB/s for 60 s. Not for the ISO: curl's retry after a stall restarts a first download
/// from byte 0, so a stalled ISO download waits on TCP and a rerun resumes the `.part`.
const STALL_LIMITS: [&str; 6] = [
    "--connect-timeout",
    "30",
    "--speed-limit",
    "1024",
    "--speed-time",
    "60",
];

/// The installer ISO in `dir`, downloaded first if needed; `log` gets each step.
pub fn fetch(spec: &DiskSpec, dir: &Path, log: &dyn Fn(&str)) -> Result<PathBuf> {
    let name = file_name(&spec.iso_url)?;
    let iso = dir.join(name);
    if iso.exists() || download(&spec.iso_url, dir, name, &[], log)? {
        check(&iso, &spec.iso_sha256, "targets.toml", log)?;
        log(&format!(
            "installer ISO {name}, sha256 {} from targets.toml",
            spec.iso_sha256
        ));
        return Ok(iso);
    }
    let Some(pointer) = &spec.iso_latest else {
        bail!(
            "downloading {} failed: the server says it is gone",
            spec.iso_url
        );
    };
    log(&format!(
        "{} is gone; looking up the ISO {pointer} names",
        spec.iso_url
    ));
    let url = sibling_url(pointer, latest_path(&get_text(pointer)?)?)?;
    let latest = file_name(&url)?;
    if latest == name {
        bail!(
            "downloading {} failed, and {pointer} still names it",
            spec.iso_url
        );
    }
    let sums = format!("{url}.sha256");
    let want =
        published_sha256(&get_text(&sums)?, latest).with_context(|| format!("reading {sums}"))?;
    let iso = dir.join(latest);
    if !iso.exists() && !download(&url, dir, latest, &HTTPS_ONLY, log)? {
        bail!("downloading {url} failed: the server says it is gone");
    }
    check(&iso, &want, &sums, log)?;
    log(&format!(
        "installer ISO {latest}, sha256 {want} from {sums}, in place of the pinned {name}: \
         pin it in targets.toml to keep it"
    ));
    Ok(iso)
}

fn file_name(url: &str) -> Result<&str> {
    url.rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .with_context(|| format!("{url} has no file name"))
}

/// Downloads `url` to `dir/name` through a `.part` file curl resumes; false when the
/// server says the file is gone ([`GONE`]). Any other failure is an error.
fn download(
    url: &str,
    dir: &Path,
    name: &str,
    curl_opts: &[&str],
    log: &dyn Fn(&str),
) -> Result<bool> {
    on_path(&["curl"])?;
    let part = dir.join(format!("{name}.part"));
    log(&format!("downloading {url}"));
    let mut curl = interrupt::spawn(
        Command::new("curl")
            .args(["-fL", "--retry", "3", "-C", "-", "-w", "%{http_code}\n"])
            .args(CONNECT_LIMIT)
            .args(curl_opts)
            .arg("-o")
            .arg(&part)
            .arg(url)
            .stdout(Stdio::piped()),
    )?;
    let status = interrupt::wait(&mut curl)?;
    if status.success() {
        fs::rename(&part, dir.join(name))?;
        return Ok(true);
    }
    let mut out = String::new();
    curl.stdout
        .take()
        .context("curl's output")?
        .read_to_string(&mut out)?;
    let http = out.lines().last().unwrap_or_default();
    match status.code() {
        Some(CURL_HTTP_ERROR) if GONE.contains(&http) => Ok(false),
        Some(CURL_HTTP_ERROR) => bail!("downloading {url} failed: the server answered HTTP {http}"),
        _ => bail!("downloading {url} failed: curl {status}"),
    }
}

/// Checks `iso` against `want` (which `source` gives) once per download: a `.sha256-ok`
/// file newer than the ISO, holding `want`, says it was.
fn check(iso: &Path, want: &str, source: &str, log: &dyn Fn(&str)) -> Result<()> {
    let name = iso.file_name().context("ISO path")?.to_string_lossy();
    let ok = iso.with_file_name(format!("{name}.sha256-ok"));
    let checked = match (
        fs::read_to_string(&ok),
        fs::metadata(&ok),
        fs::metadata(iso),
    ) {
        (Ok(text), Ok(m), Ok(i)) => {
            m.modified()? >= i.modified()?
                && text
                    .split_whitespace()
                    .next()
                    .is_some_and(|got| got.eq_ignore_ascii_case(want))
        }
        _ => false,
    };
    if checked {
        return Ok(());
    }
    log(&format!("checking the sha256 of {}", iso.display()));
    let got = sha256(iso)?;
    if !got.eq_ignore_ascii_case(want) {
        bail!(
            "{} has sha256 {got}, {source} says {want}; delete it to download it again",
            iso.display()
        );
    }
    fs::write(&ok, format!("{got}  {name}\n"))?;
    Ok(())
}

fn sha256(path: &Path) -> Result<String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .context("running sha256sum")?;
    if !out.status.success() {
        bail!("sha256sum {} failed", path.display());
    }
    String::from_utf8(out.stdout)?
        .split_whitespace()
        .next()
        .map(String::from)
        .context("no sha256sum output")
}

/// A small text file (a pointer or a checksum file), over https only.
fn get_text(url: &str) -> Result<String> {
    on_path(&["curl"])?;
    let out = interrupt::output(
        Command::new("curl")
            .args(["-fsSL", "--retry", "3", "--max-filesize", "1048576"])
            .args(STALL_LIMITS)
            .args(HTTPS_ONLY)
            .arg(url),
        None,
    )?;
    if !out.status.success() {
        bail!(
            "fetching {url} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    String::from_utf8(out.stdout).with_context(|| format!("{url} is not text"))
}

/// The lines of a text file that may be PGP clearsigned: the message's own lines, without
/// the armor, its headers, the signature, comments (`#`) and blank lines.
fn body_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut in_headers = false;
    for line in text.lines().map(str::trim_end) {
        if line == "-----BEGIN PGP SIGNATURE-----" {
            break;
        }
        if line == "-----BEGIN PGP SIGNED MESSAGE-----" {
            in_headers = true;
        } else if in_headers {
            in_headers = !line.is_empty();
        } else if !line.is_empty() && !line.starts_with('#') {
            lines.push(line.strip_prefix("- ").unwrap_or(line));
        }
    }
    lines
}

/// The path a distro's latest pointer names: Gentoo's `latest-*.txt`, comments and then
/// `<path> <size>` lines; the first path.
fn latest_path(text: &str) -> Result<&str> {
    body_lines(text)
        .into_iter()
        .find_map(|line| line.split_whitespace().next())
        .context("the latest pointer names no file")
}

/// `rel`, a path the pointer at `pointer` names, as a URL in the pointer's directory: a
/// plain relative path only, nothing that leaves it.
fn sibling_url(pointer: &str, rel: &str) -> Result<String> {
    let plain = rel
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && rel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b));
    if !plain {
        bail!("the latest pointer names {rel:?}, not a relative path");
    }
    let dir = pointer
        .rfind('/')
        .filter(|_| pointer.starts_with("https://"))
        .map(|i| &pointer[..=i])
        .with_context(|| format!("{pointer} is not an https URL"))?;
    Ok(format!("{dir}{rel}"))
}

/// The sha256 a checksum file gives for `file`: `<hex>  <name>` lines (`*<name>` in binary
/// mode), as `sha256sum` writes them, maybe PGP clearsigned.
fn published_sha256(text: &str, file: &str) -> Result<String> {
    let mut found: Vec<&str> = body_lines(text)
        .into_iter()
        .filter_map(|line| {
            let (hash, rest) = line.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            (rest.strip_prefix('*').unwrap_or(rest) == file).then_some(hash)
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    match found[..] {
        [hash] if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(hash.to_ascii_lowercase())
        }
        [] => bail!("no sha256 for {file}"),
        [hash] => bail!("{hash:?} for {file} is not a sha256"),
        _ => bail!("more than one sha256 for {file}"),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;
    use crate::targets::Installer;

    const POINTER: &str =
        "https://distfiles.gentoo.org/releases/amd64/autobuilds/latest-install-amd64-minimal.txt";

    /// Gentoo's latest-install-amd64-minimal.txt as published, clearsigned.
    const GENTOO_LATEST: &str = "-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA256

# Latest as of Mon, 14 Dec 2026 09:15:00 +0000
# ts=1797239700
20261206T170153Z/install-amd64-minimal-20261206T170153Z.iso 1052233728
-----BEGIN PGP SIGNATURE-----

iQFPBAEBCAA5FiEEU05CCatJ7uHBnZYWLERpXbn2BD0FAmsftP8bFIAAAAAABAAO
=cQkA
-----END PGP SIGNATURE-----
";

    /// Gentoo's `<iso>.sha256` as published, clearsigned.
    const GENTOO_SHA256: &str = "-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA256

# SHA256 HASH
24259e1f329bdd9d6d2efd0dd342bbedfc7b0810c793887196910f7c16ed4322  install-amd64-minimal-20261206T170153Z.iso
-----BEGIN PGP SIGNATURE-----

iQFPBAEBCAA5FiEEU05CCatJ7uHBnZYWLERpXbn2BD0FAmsVousbFIAAAAAABAAO
=uzXB
-----END PGP SIGNATURE-----
";

    /// Each row: the pointer file's text, and the ISO URL it resolves to or a fragment of
    /// the error.
    #[test]
    fn latest_pointer_names_an_iso_next_to_it() {
        let dir = "https://distfiles.gentoo.org/releases/amd64/autobuilds/";
        let rows: [(&str, &str, Result<String, &str>); 7] = [
            (
                "clearsigned, as Gentoo publishes it",
                GENTOO_LATEST,
                Ok(format!(
                    "{dir}20261206T170153Z/install-amd64-minimal-20261206T170153Z.iso"
                )),
            ),
            (
                "unsigned, first entry",
                "# Latest\na/one.iso 10\nb/two.iso 20\n",
                Ok(format!("{dir}a/one.iso")),
            ),
            ("no entry", "# Latest as of today\n\n", Err("names no file")),
            (
                "a path out of the pointer's directory",
                "../../x86/install.iso 10\n",
                Err("not a relative path"),
            ),
            (
                "an absolute path",
                "/releases/install.iso 10\n",
                Err("not a relative path"),
            ),
            (
                "a URL",
                "https://elsewhere.example/install.iso 10\n",
                Err("not a relative path"),
            ),
            (
                "an escaped path out of it",
                "%2e%2e/x86/install.iso 10\n",
                Err("not a relative path"),
            ),
        ];
        for (row, text, want) in rows {
            let got = latest_path(text).and_then(|rel| sibling_url(POINTER, rel));
            assert_row(row, want, got);
        }
    }

    /// A row's result: the value it wants, or an error holding the fragment it wants.
    fn assert_row<T: PartialEq + std::fmt::Debug>(
        row: &str,
        want: Result<T, &str>,
        got: Result<T>,
    ) {
        match (want, got) {
            (Ok(want), Ok(got)) => assert_eq!(got, want, "{row}"),
            (Err(frag), Err(e)) => {
                assert!(
                    format!("{e:#}").contains(frag),
                    "{row}: error {e:#} lacks {frag:?}"
                )
            }
            (want, got) => panic!("{row}: want {want:?}, got {got:?}"),
        }
    }

    /// Each row: the checksum file's text, the file looked up, and its sha256 or a
    /// fragment of the error.
    #[test]
    fn published_checksum_gives_the_iso_sha256() {
        let iso = "install-amd64-minimal-20261206T170153Z.iso";
        let sha = "24259e1f329bdd9d6d2efd0dd342bbedfc7b0810c793887196910f7c16ed4322";
        let other = "97f3d7ffb032c3eb3b23d2c8be9cc76e60c2c1f2c0146ba5ba9fe01cafae0fd8";
        let binary = format!("{other} *a.iso\n{} *{iso}\n", sha.to_uppercase());
        let twice = format!("{sha}  {iso}\n{other}  {iso}\n");
        let short = format!("{}  {iso}\n", &sha[..40]);
        let rows: [(&str, &str, &str, Result<&str, &str>); 5] = [
            (
                "clearsigned, as Gentoo publishes it",
                GENTOO_SHA256,
                iso,
                Ok(sha),
            ),
            ("binary mode, among others", &binary, iso, Ok(sha)),
            (
                "another file's only",
                GENTOO_SHA256,
                "other.iso",
                Err("no sha256 for other.iso"),
            ),
            (
                "two different sums",
                &twice,
                iso,
                Err("more than one sha256"),
            ),
            ("not a sha256", &short, iso, Err("is not a sha256")),
        ];
        for (row, text, file, want) in rows {
            assert_row(row, want.map(String::from), published_sha256(text, file));
        }
    }

    /// Each row writes its files into the same directory in turn, then fetches its pinned
    /// URL and sha256, with a pointer set that never answers. A row wants the ISO or an
    /// error fragment, and the build log's steps: the pinned ISO must match the sha256 in
    /// force (a check passed against another one does not count), and only a pinned URL
    /// that is gone tries the pointer.
    #[test]
    fn fetch_checks_the_pinned_iso_and_falls_back_only_when_gone() {
        let _scripts = crate::scenario::SCRIPTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-scratch/iso-fetch");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let right = "c0ecd44b6e5c2a957f222a2e0b71e4d1ffdde9c1b77d0309a20bd96bbec6939a";
        let other = "24259e1f329bdd9d6d2efd0dd342bbedfc7b0810c793887196910f7c16ed4322";
        let marker = format!("{right}  x.iso\n");
        let missing = format!("file://{}/y.iso", dir.display());
        let http = status_server();
        let answers = |status| format!("{http}/{status}/y.iso");
        let (forbidden, not_found, removed) = (answers(403), answers(404), answers(410));
        let pointer = "https://127.0.0.1:1/latest.txt";
        let cached = "file:///nowhere/x.iso";
        let iso = Ok("x.iso");
        let fallback = Err("fetching https://127.0.0.1:1/latest.txt failed");
        // (row, files written first, pinned URL, its sha256, the ISO or an error, log steps)
        type Row<'a> = (
            &'a str,
            &'a [(&'a str, &'a str)],
            &'a str,
            &'a str,
            Result<&'a str, &'a str>,
            &'a str,
        );
        let rows: [Row; 7] = [
            (
                "first check, right sha256",
                &[("x.iso", "distrohop\n")],
                cached,
                right,
                iso,
                "checking, installer",
            ),
            (
                "checked before, now another sha256",
                &[],
                cached,
                other,
                Err("has sha256"),
                "checking",
            ),
            (
                "checked before, the same sha256, the bytes changed",
                &[("x.iso", "changed\n"), ("x.iso.sha256-ok", &marker)],
                cached,
                right,
                iso,
                "installer",
            ),
            (
                "a missing file:// URL",
                &[],
                &missing,
                right,
                Err("y.iso failed: curl exit"),
                "downloading",
            ),
            (
                "HTTP 403",
                &[],
                &forbidden,
                right,
                Err("y.iso failed: the server answered HTTP 403"),
                "downloading",
            ),
            (
                "HTTP 404",
                &[],
                &not_found,
                right,
                fallback,
                "downloading, is gone",
            ),
            (
                "HTTP 410",
                &[],
                &removed,
                right,
                fallback,
                "downloading, is gone",
            ),
        ];
        for (row, files, url, sha256, want, steps) in rows {
            for (name, text) in files {
                fs::write(dir.join(name), text).unwrap();
            }
            let spec = DiskSpec {
                installer: Installer::GentooLivecd,
                iso_url: url.into(),
                iso_sha256: sha256.into(),
                iso_latest: Some(pointer.into()),
                recipe: String::new(),
                disk_gib: 30,
                swap_gib: None,
            };
            let log = RefCell::new(Vec::new());
            let got = fetch(&spec, &dir, &|msg| {
                let step = ["downloading", "is gone", "checking", "installer"]
                    .into_iter()
                    .find(|s| msg.contains(s));
                log.borrow_mut().extend(step);
            });
            assert_eq!(log.borrow().join(", "), steps, "{row}: the log's steps");
            assert_row(row, want.map(|name| dir.join(name)), got);
        }
    }

    /// A local HTTP server that answers `GET /<status>/...` with that status; its URL.
    fn status_server() -> String {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut conn in server.incoming().map_while(Result::ok) {
                let mut lines = BufReader::new(&conn).lines().map_while(Result::ok);
                let status = lines.next().unwrap_or_default();
                let status = status.split('/').nth(1).unwrap_or("500").to_string();
                lines.take_while(|l| !l.is_empty()).for_each(drop);
                let head = format!("HTTP/1.1 {status} -\r\nContent-Length: 0\r\n\r\n");
                let _ = conn.write_all(head.as_bytes());
            }
        });
        url
    }
}
