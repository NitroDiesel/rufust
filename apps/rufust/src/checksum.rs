//! The Checksums dialog's background job: hashes one image and can be
//! cancelled. Every message carries the generation of the job it belongs to,
//! so a result that arrives after the image or the dialog changed is dropped
//! instead of being shown for the wrong file.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use md5::Md5;
use rufust_core::progress::CancellationToken;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

const CHUNK: usize = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub enum Update {
    /// Percent of the file read so far.
    Progress(f32),
    /// The digests as text, or why there are none.
    Finished(Result<String, String>),
}

/// What the Checksums dialog shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct View {
    pub name: String,
    pub running: bool,
    pub progress: f32,
    pub text: String,
    pub error: String,
}

/// At most one checksum job, and what the dialog shows of it.
#[derive(Debug, Default)]
pub struct Checksums {
    generation: u64,
    running: Option<CancellationToken>,
    pub view: View,
}

impl Checksums {
    /// Start a job for `path`, or `None` while one is already running.
    pub fn begin(&mut self, path: &Path) -> Option<(u64, CancellationToken)> {
        if self.running.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        let cancel = CancellationToken::new();
        self.running = Some(cancel.clone());
        self.view = View {
            name: file_name(path),
            running: true,
            ..View::default()
        };
        Some((self.generation, cancel))
    }

    /// Stop the job, if any, and forget its result: the image changed, a
    /// write is starting, or the dialog closed.
    pub fn discard(&mut self) {
        if let Some(cancel) = self.running.take() {
            cancel.request();
        }
        self.generation = self.generation.wrapping_add(1);
        self.view = View::default();
    }

    /// Take a message from job `generation`. False when it is not the current
    /// job's, and so changed nothing.
    pub fn update(&mut self, generation: u64, update: Update) -> bool {
        if generation != self.generation || self.running.is_none() {
            return false;
        }
        match update {
            Update::Progress(percent) => self.view.progress = percent,
            Update::Finished(result) => {
                self.running = None;
                self.view.running = false;
                match result {
                    Ok(text) => self.view.text = text,
                    Err(error) => self.view.error = error,
                }
            }
        }
        true
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Hash `path` on its own thread, reporting through `send`. Nothing more is
/// sent once `cancel` is requested.
pub fn spawn(
    path: PathBuf,
    cancel: CancellationToken,
    send: impl Fn(Update) + Send + 'static,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("checksums".into())
        .spawn(move || {
            let result = hash(&path, &cancel, |percent| send(Update::Progress(percent)));
            match result {
                Ok(Some(text)) => send(Update::Finished(Ok(text))),
                Ok(None) => {}
                Err(error) => send(Update::Finished(Err(format!(
                    "Could not read {}: {error}",
                    path.display()
                )))),
            }
        })
        .map(drop)
}

/// The file's name, size, and digests, or `None` when cancelled. MD5 and
/// SHA-1 are only for comparing with sums a publisher lists.
fn hash(
    path: &Path,
    cancel: &CancellationToken,
    progress: impl Fn(f32),
) -> io::Result<Option<String>> {
    let mut file = File::open(path)?;
    let total = file.metadata()?.len();
    let (mut md5, mut sha1) = (Md5::new(), Sha1::new());
    let (mut sha256, mut sha512) = (Sha256::new(), Sha512::new());
    let mut buffer = vec![0u8; CHUNK];
    let mut done = 0u64;
    let mut reported = Instant::now();
    loop {
        if cancel.is_requested() {
            return Ok(None);
        }
        let read = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let chunk = &buffer[..read];
        md5.update(chunk);
        sha1.update(chunk);
        sha256.update(chunk);
        sha512.update(chunk);
        done += read as u64;
        if reported.elapsed() >= PROGRESS_INTERVAL {
            reported = Instant::now();
            progress((done as f64 / total.max(1) as f64 * 100.0).min(100.0) as f32);
        }
    }
    if done != total {
        return Err(io::Error::other("the file changed while it was being read"));
    }
    Ok(Some(format!(
        "{}\n{}\n\nMD5\n{}\n\nSHA-1\n{}\n\nSHA-256\n{}\n\nSHA-512\n{}",
        file_name(path),
        rufust_image::format_size(total),
        hex(&md5.finalize()),
        hex(&sha1.finalize()),
        hex(&sha256.finalize()),
        hex(&sha512.finalize()),
    )))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("rufust-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("write hash fixture");
        path
    }

    #[test]
    fn the_result_names_the_file_and_carries_every_digest() {
        let path = fixture("sums.iso", b"rufust");
        let text = hash(&path, &CancellationToken::new(), |_| {})
            .expect("readable")
            .expect("not cancelled");
        let expected = rufust_image::compute_checksums(&path, true, true, true, true)
            .expect("reference digests");
        std::fs::remove_file(&path).expect("remove hash fixture");
        assert!(text.starts_with(&format!("{}\n6 B\n", file_name(&path))));
        // printf 'rufust' | sha256sum
        assert!(text
            .contains("SHA-256\n951fee75885b083f4164bbcdf9bc55bf3fb87cee98606de758bb9f39fcf4e1ac"));
        for digest in [
            expected.md5,
            expected.sha1,
            expected.sha256,
            expected.sha512,
        ] {
            assert!(text.contains(&digest.expect("requested digest")));
        }
    }

    #[test]
    fn a_cancelled_job_reads_nothing_more_and_sends_nothing() {
        let path = fixture("cancelled.iso", &vec![1u8; 3 * CHUNK]);
        let cancel = CancellationToken::new();
        cancel.request();
        assert!(hash(&path, &cancel, |_| panic!("no progress"))
            .expect("readable")
            .is_none());
        let (sender, receiver) = std::sync::mpsc::channel();
        spawn(path.clone(), cancel, move |update| {
            let _ = sender.send(update);
        })
        .expect("spawn");
        // The sender is dropped with the thread, without a message.
        assert!(receiver.recv().is_err());
        std::fs::remove_file(path).expect("remove hash fixture");
    }

    #[test]
    fn a_missing_file_is_an_error_that_names_it() {
        let (sender, receiver) = std::sync::mpsc::channel();
        spawn(
            std::env::temp_dir().join("rufust-no-such-image.iso"),
            CancellationToken::new(),
            move |update| {
                let _ = sender.send(update);
            },
        )
        .expect("spawn");
        let Ok(Update::Finished(Err(error))) = receiver.recv() else {
            panic!("expected an error");
        };
        assert!(error.contains("rufust-no-such-image.iso"), "{error}");
    }

    #[test]
    fn one_job_runs_at_a_time_and_late_messages_are_dropped() {
        let mut sums = Checksums::default();
        let (first, cancel) = sums.begin(Path::new("/images/a.iso")).expect("first job");
        assert!(sums.begin(Path::new("/images/a.iso")).is_none());
        assert!(sums.update(first, Update::Progress(40.0)));
        assert_eq!(
            (sums.view.name.as_str(), sums.view.progress),
            ("a.iso", 40.0)
        );

        // Image B replaces A while A is still hashing.
        sums.discard();
        assert!(cancel.is_requested());
        assert_eq!(sums.view, View::default());
        assert!(!sums.update(first, Update::Finished(Ok("A".into()))));
        let (second, _) = sums.begin(Path::new("/images/b.iso")).expect("second job");
        assert!(!sums.update(first, Update::Finished(Ok("A".into()))));
        assert!(sums.view.running && sums.view.text.is_empty());
        assert!(sums.update(second, Update::Finished(Ok("B".into()))));
        assert_eq!(
            (sums.view.name.as_str(), sums.view.text.as_str()),
            ("b.iso", "B")
        );
        assert!(!sums.view.running);
        // A finished job takes no more messages, and a new one may start.
        assert!(!sums.update(second, Update::Progress(1.0)));
        assert!(sums.begin(Path::new("/images/b.iso")).is_some());
    }
}
