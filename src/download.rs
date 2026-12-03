//! Downloading a release's pre-built declarations from this ascot's own GitHub release into
//! `~/.ascot`, checksum verified, where [`crate::release`] then finds them. Part of the `network`
//! feature.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::release::{Release, cache_dir};

const RELEASES: &str = "https://github.com/intersystems-community/ascot/releases/download";

/// Downloads `release`'s declaration file into `~/.ascot` and returns its path; one already there
/// is returned as is.
pub(crate) fn fetch(release: &Release<'_>) -> Result<PathBuf, String> {
    // A release carries its own files; a build with no release yet finds them on the
    // `declarations` release.
    let own = format!("{RELEASES}/v{}", env!("CARGO_PKG_VERSION"));
    fetch_into(
        release,
        &[&own, &format!("{RELEASES}/declarations")],
        &cache_dir()?,
    )
}

fn sha256(bytes: &[u8]) -> String {
    (Sha256::digest(bytes).iter())
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// `ascot declare --iris <release>`: saves the release's declaration file, gzipped as released,
/// to `out`, or under its own name in `~/.ascot`, and returns where. `None` for a live instance's
/// URL, which is not this function's to declare.
pub fn declare_release(
    iris: &str,
    namespace: Option<&str>,
    out: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let own = format!("{RELEASES}/v{}", env!("CARGO_PKG_VERSION"));
    let bases = [own.as_str(), &format!("{RELEASES}/declarations")];
    declare_release_from(iris, namespace, out, &bases, std::env::home_dir())
}

fn declare_release_from(
    iris: &str,
    namespace: Option<&str>,
    out: Option<&Path>,
    bases: &[&str],
    home: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    let Some(release) = Release::parse(iris) else {
        if iris.contains("://") && !iris.starts_with("file://") {
            return Ok(None);
        }
        return Err(format!(
            "--iris {iris}: declare takes an instance (http://user:password@host:port) or a \
             release (latest, 2026.2, irishealth-community:latest:HSLIB)"
        ));
    };
    if let Some(namespace) = namespace {
        return Err(format!(
            "--iris-namespace is for an instance; a release names its namespace after its tag: \
             {}:{}:{namespace}",
            release.image, release.tag
        ));
    }
    let out = match out {
        Some(out) => out.to_path_buf(),
        None => {
            let dir = home
                .ok_or("cannot find the home directory; give the file to write")?
                .join(".ascot");
            let path = dir.join(release.asset());
            eprintln!("declare: no file given; writing to {}", path.display());
            path
        }
    };
    let (_, body) = download(&release, bases, &out)?;
    if let Some(dir) = out.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    fs::write(&out, &body).map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    eprintln!(
        "namespace {} of {}:{} written to {}",
        release.namespace(),
        release.image,
        release.tag,
        out.display()
    );
    Ok(Some(out))
}

pub(crate) fn fetch_into(
    release: &Release<'_>,
    bases: &[&str],
    dir: &Path,
) -> Result<PathBuf, String> {
    let path = dir.join(release.asset());
    if path.exists() {
        return Ok(path);
    }
    let (url, body) = download(release, bases, dir)?;
    let mut text = Vec::new();
    flate2::read::GzDecoder::new(&body[..])
        .read_to_end(&mut text)
        .map_err(|e| format!("{url} is not a gzip file: {e}"))?;
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    // Written whole under a name of this thread's own, then renamed: no run loads another's half file.
    let id = format!("{}-{:?}", std::process::id(), std::thread::current().id());
    let part = path.with_extension(format!("{id}.part"));
    fs::write(&part, &text).map_err(|e| format!("cannot write {}: {e}", part.display()))?;
    fs::rename(&part, &path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    eprintln!(
        "--iris {release}: saved {} ({} MB)",
        path.display(),
        text.len() / 1_000_000
    );
    Ok(path)
}

/// The release's gzipped declaration file, checksum verified, and the URL it came from.
fn download(release: &Release<'_>, bases: &[&str], to: &Path) -> Result<(String, Vec<u8>), String> {
    let asset = release.asset();
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(300)))
            .tls_config(tls)
            .build(),
    );
    let (mut url, mut body) = (String::new(), Err(String::new()));
    for base in bases {
        url = format!("{}/{asset}", base.trim_end_matches('/'));
        eprintln!("--iris {release}: downloading {url} into {}", to.display());
        body = get(&agent, &url);
        if body.is_ok() {
            break;
        }
    }
    let body = body?;
    let expected = String::from_utf8_lossy(&get(&agent, &format!("{url}.sha256"))?)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let digest = sha256(&body);
    if digest != expected {
        return Err(format!(
            "{url} does not match its checksum ({digest} rather than {expected}); nothing saved"
        ));
    }
    Ok((url, body))
}

fn get(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut response = agent.get(url).call().map_err(|e| format!("{url}: {e}"))?;
    response
        .body_mut()
        .with_config()
        .limit(256 << 20)
        .read_to_vec()
        .map_err(|e| format!("{url}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iris::Declarations;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    fn gzipped(text: &str) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn server(routes: Vec<(String, Vec<u8>)>) -> (String, Arc<Mutex<usize>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(Mutex::new(0));
        let count = hits.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("");
                *count.lock().unwrap() += 1;
                let response = match routes.iter().find(|(p, _)| p == path) {
                    Some((_, body)) => {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(body);
                        r
                    }
                    None => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = stream.write_all(&response);
            }
        });
        (url, hits)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ascot-prebuilt-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn release(iris: &str) -> Release<'_> {
        Release::parse(iris).unwrap()
    }

    fn serving(iris: &str) -> (String, Arc<Mutex<usize>>) {
        let declarations = Declarations {
            version: crate::declared::DECLARATIONS_VERSION.to_string(),
            namespace: "%SYS".to_string(),
            ..Default::default()
        };
        let gz = gzipped(&serde_json::to_string(&declarations).unwrap());
        let asset = release(iris).asset();
        let sum = format!("{}  {asset}\n", sha256(&gz));
        server(vec![
            (format!("/{asset}"), gz),
            (format!("/{asset}.sha256"), sum.into_bytes()),
        ])
    }

    #[test]
    fn a_release_is_downloaded_checked_unpacked_and_then_read_from_the_cache() {
        let (url, hits) = serving("2026.2");
        let dir = temp_dir("ok");
        let path = fetch_into(&release("2026.2"), &[&url], &dir).unwrap();
        assert_eq!(path, dir.join("iris-community-2026.2.ascot.decls"));
        assert_eq!(Declarations::load(&path).unwrap().namespace, "%SYS");
        assert_eq!(*hits.lock().unwrap(), 2);
        assert_eq!(fetch_into(&release("2026.2"), &[&url], &dir).unwrap(), path);
        assert_eq!(
            *hits.lock().unwrap(),
            2,
            "the cached file is read without a request"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_corrupt_or_missing_download_saves_nothing() {
        let gz = gzipped("{}");
        let (url, _) = server(vec![
            (format!("/{}", release("2026.1").asset()), gz),
            (
                format!("/{}.sha256", release("2026.1").asset()),
                b"0000 wrong\n".to_vec(),
            ),
        ]);
        let dir = temp_dir("bad");
        let err = fetch_into(&release("2026.1"), &[&url], &dir).unwrap_err();
        assert!(err.contains("checksum"), "{err}");
        let err = fetch_into(&release("2024.1"), &[&url], &dir).unwrap_err();
        assert!(err.contains("404"), "{err}");
        assert!(!dir.exists(), "nothing is written for a failed download");
    }

    #[test]
    fn a_release_without_the_file_falls_back_to_the_next_location() {
        let (empty, empty_hits) = server(vec![]);
        let (url, hits) = serving("2026.2");
        let dir = temp_dir("fallback");
        let path = fetch_into(&release("2026.2"), &[&empty, &url], &dir).unwrap();
        assert_eq!(path, dir.join("iris-community-2026.2.ascot.decls"));
        assert_eq!(*empty_hits.lock().unwrap(), 1);
        assert_eq!(*hits.lock().unwrap(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn declare_saves_a_release_gzipped_to_the_file_or_under_its_name_in_the_home() {
        let (url, _) = serving("2026.2:USER");
        let home = temp_dir("declare");
        let file = home.join("given/x.ascot.decls");
        let declare = |iris, namespace, out| {
            declare_release_from(iris, namespace, out, &[&url], Some(home.clone()))
        };
        assert_eq!(
            declare("2026.2:USER", None, Some(&file)).unwrap(),
            Some(file.clone())
        );
        let default = home.join(".ascot/iris-community-2026.2.USER.ascot.decls");
        assert_eq!(
            declare("iris-community:2026.2:USER", None, None).unwrap(),
            Some(default.clone())
        );
        for path in [&file, &default] {
            assert_eq!(fs::read(path).unwrap()[..2], [0x1f, 0x8b], "gzipped");
            assert!(crate::iris::open(path.to_str().unwrap(), None).is_ok());
        }
        fs::remove_dir_all(&home).unwrap();

        let err = declare("2026.2", Some("USER"), Some(&file)).unwrap_err();
        assert!(err.ends_with("iris-community:2026.2:USER"), "{err}");
        for not_declared in ["none", "x.ascot.decls", "file:///x.ascot.decls"] {
            let err = declare(not_declared, None, Some(&file)).unwrap_err();
            assert!(err.contains("declare takes"), "{err}");
        }
        assert_eq!(declare("http://localhost:52773", None, None), Ok(None));
        assert!(!home.exists(), "nothing is written for a refused --iris");
    }

    #[test]
    fn declare_saves_nothing_for_a_bad_checksum() {
        let asset = release("2026.1").asset();
        let (url, _) = server(vec![
            (format!("/{asset}"), gzipped("{}")),
            (format!("/{asset}.sha256"), b"0000 wrong\n".to_vec()),
        ]);
        let home = temp_dir("declare-bad");
        let err = declare_release_from("2026.1", None, None, &[&url], Some(home.clone()));
        assert!(err.unwrap_err().contains("checksum"));
        assert!(!home.exists());
    }
}
