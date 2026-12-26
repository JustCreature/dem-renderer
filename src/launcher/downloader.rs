use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

pub struct DownloadEntry {
    pub url: String,
    pub dest_path: PathBuf,
    pub display_name: String,
}

#[derive(Clone, Default)]
pub struct DownloadProgress {
    /// 0-based index within the full manifest (for the stats "N / total" display).
    pub file_index: usize,
    pub total_files: usize,
    pub display_name: String,
    /// Bytes downloaded in this session only (excludes pre-existing file content).
    pub bytes_done: u64,
    /// Total bytes that need to be downloaded in this session (0 during check phase).
    pub bytes_total: u64,
    /// Bytes received so far for the current file (including any pre-existing bytes from resume).
    pub current_file_bytes: u64,
    /// Full size of the current file (0 if unknown).
    pub current_file_size: u64,
    pub is_complete: bool,
    pub error: Option<String>,
}

/// A manifest entry that still needs (part of) a download.
struct FileTask<'a> {
    global_idx: usize,
    entry: &'a DownloadEntry,
    /// Full size on the server; `None` when it did not tell us.
    remote_size: Option<u64>,
    /// Bytes already in the `.partial` file.
    resume_from: u64,
}

impl FileTask<'_> {
    /// Bytes we expect to transfer, as far as we know before asking for the file.
    fn planned_bytes(&self) -> u64 {
        self.remote_size
            .map_or(0, |size| size.saturating_sub(self.resume_from))
    }
}

/// How far the current file has got.
struct Transfer {
    /// Bytes received by this request.
    fetched: u64,
    /// Bytes this request delivers in total (0 if unknown).
    to_fetch: u64,
    /// Bytes on disk, including those from an earlier run.
    file_bytes: u64,
    /// Full size of the file (0 if unknown).
    file_size: u64,
}

fn all_entries(tiles_dir: &Path) -> Vec<DownloadEntry> {
    let mut entries = Vec::new();

    // Camera tile + east + south + south-east of default camera position (N47/E011)
    for (lat, lon) in [(47u32, 11u32), (47, 12), (46, 11), (46, 12)] {
        let name = format!("Copernicus_DSM_COG_10_N{lat:02}_00_E{lon:03}_00_DEM");
        entries.push(DownloadEntry {
            url: format!("https://copernicus-dem-30m.s3.amazonaws.com/{name}/{name}.tif"),
            dest_path: tiles_dir.join(&name).join(format!("{name}.tif")),
            display_name: format!("{name}.tif"),
        });
    }

    entries.push(DownloadEntry {
        url: "https://data.bev.gv.at/download/DGM/Hoehenraster/DGM_R5.tif".to_string(),
        dest_path: tiles_dir.join("big_size").join("DGM_R5.tif"),
        display_name: "DGM_R5.tif".to_string(),
    });

    entries.push(DownloadEntry {
        url: "https://data.bev.gv.at/download/ALS/DTM/20240915/ALS_DTM_CRS3035RES50000mN2650000E4400000.tif".to_string(),
        dest_path: tiles_dir.join("big_size").join("CRS3035RES50000mN2650000E4400000.tif"),
        display_name: "CRS3035RES50000mN2650000E4400000.tif".to_string(),
    });

    entries.push(DownloadEntry {
        url: "https://data.bev.gv.at/download/ALS/DTM/20240915/ALS_DTM_CRS3035RES50000mN2650000E4450000.tif".to_string(),
        dest_path: tiles_dir.join("big_size").join("CRS3035RES50000mN2650000E4450000.tif"),
        display_name: "CRS3035RES50000mN2650000E4450000.tif".to_string(),
    });

    entries
}

/// Unfinished downloads live next to the tile under this name. Whatever sits at a
/// tile's real path is therefore a finished file and is only ever replaced by another
/// finished file, never truncated or written to in place.
fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

fn size_on_disk(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

#[derive(Debug, PartialEq, Eq)]
enum FilePlan {
    Keep,
    Fetch { resume_from: u64 },
}

/// Decide what to do with one manifest entry, given the sizes of the finished file and
/// the partial one (0 = absent) and the size the server reports.
fn plan_file(finished: u64, partial: u64, remote: Option<u64>) -> FilePlan {
    match remote {
        // Not knowing the remote size (offline, server error) says nothing about the
        // file we already have, so it is no reason to download it again.
        None if finished > 0 => FilePlan::Keep,
        Some(size) if finished == size => FilePlan::Keep,
        // More bytes than the remote file has: these belong to something else.
        Some(size) if partial > size => FilePlan::Fetch { resume_from: 0 },
        _ => FilePlan::Fetch {
            resume_from: partial,
        },
    }
}

fn content_length(headers: &ureq::http::HeaderMap) -> Option<u64> {
    headers.get("content-length")?.to_str().ok()?.parse().ok()
}

fn remote_size(url: &str) -> Option<u64> {
    let resp = ureq::head(url)
        .header("Accept-Encoding", "identity")
        .call()
        .ok()?;
    content_length(resp.headers()).filter(|&size| size > 0)
}

/// GET `url`, asking the server to skip the first `resume_from` bytes.
fn request(url: &str, resume_from: u64) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    // Sizes and ranges below are counted in file bytes, so rule out a compressed body.
    let req = ureq::get(url).header("Accept-Encoding", "identity");
    if resume_from > 0 {
        req.header("Range", format!("bytes={resume_from}-")).call()
    } else {
        req.call()
    }
}

/// Download one file into its `.partial` and move it into place once it is complete.
/// On any error the partial file stays behind for the next attempt to resume.
///
/// `on_progress` returns `false` when nobody is listening any more.
fn fetch_file(
    task: &FileTask,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(Transfer) -> bool,
) -> Result<(), String> {
    let dest = &task.entry.dest_path;
    let partial = partial_path(dest);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {e}"))?;
    }

    // All bytes can already be here if the app was closed just before the rename.
    let mut file_size = task.remote_size;
    if file_size != Some(task.resume_from) {
        let resp = match request(&task.entry.url, task.resume_from) {
            // "Range not satisfiable": our partial file does not fit the remote one.
            Err(ureq::Error::StatusCode(416)) if task.resume_from > 0 => {
                request(&task.entry.url, 0)
            }
            other => other,
        }
        .map_err(|e| format!("GET failed: {e}"))?;

        // Only a 206 continues where we stopped. A server that ignores Range answers
        // 200 with the whole file; appending that would corrupt what we have.
        let offset = if resp.status() == 206 {
            task.resume_from
        } else {
            0
        };
        let body_size = content_length(resp.headers());
        file_size = body_size.map(|n| offset + n).or(file_size);

        // The server has answered with data, so it is now safe to touch the partial.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(offset > 0)
            .truncate(offset == 0)
            .open(&partial)
            .map_err(|e| format!("open failed: {e}"))?;

        let mut writer = BufWriter::new(file);
        let mut reader = resp.into_body().into_reader();
        let mut chunk = vec![0u8; 65536];
        let mut fetched = 0u64;
        loop {
            let n = reader
                .read(&mut chunk)
                .map_err(|e| format!("read error: {e}"))?;
            // Checked after the read, which can block for a long time: a cancelled
            // worker must not write into a file that a newer one may have opened.
            if cancel.load(Ordering::Relaxed) {
                return Err("Cancelled".to_string());
            }
            if n == 0 {
                break;
            }
            writer
                .write_all(&chunk[..n])
                .map_err(|e| format!("write error: {e}"))?;
            fetched += n as u64;
            let listening = on_progress(Transfer {
                fetched,
                to_fetch: body_size.unwrap_or(0),
                file_bytes: offset + fetched,
                file_size: file_size.unwrap_or(0),
            });
            if !listening {
                return Err("Cancelled".to_string());
            }
        }
        writer.flush().map_err(|e| format!("write error: {e}"))?;
    }

    let on_disk = size_on_disk(&partial);
    if let Some(size) = file_size
        && on_disk != size
    {
        return Err(format!("download incomplete: {on_disk} of {size} bytes"));
    }
    std::fs::rename(&partial, dest).map_err(|e| format!("rename failed: {e}"))
}

pub fn begin_download(tiles_dir: PathBuf) -> (mpsc::Receiver<DownloadProgress>, Arc<AtomicBool>) {
    let (tx, rx) = mpsc::channel::<DownloadProgress>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_clone = Arc::clone(&cancel);

    std::thread::spawn(move || run_download(&all_entries(&tiles_dir), &tx, &cancel_clone));

    (rx, cancel)
}

fn run_download(
    entries: &[DownloadEntry],
    tx: &mpsc::Sender<DownloadProgress>,
    cancel: &AtomicBool,
) {
    let total_files = entries.len();

    // Show the card immediately before any network activity.
    if tx
        .send(DownloadProgress {
            total_files,
            display_name: "Checking files…".to_string(),
            ..DownloadProgress::default()
        })
        .is_err()
    {
        return;
    }

    // Phase 1: check which files need downloading
    let mut tasks: Vec<FileTask> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let remote_size = remote_size(&entry.url);
        let finished = size_on_disk(&entry.dest_path);
        let partial = size_on_disk(&partial_path(&entry.dest_path));
        match plan_file(finished, partial, remote_size) {
            FilePlan::Keep => {
                // Already complete — send a brief progress tick so the card updates.
                let _ = tx.send(DownloadProgress {
                    file_index: i,
                    total_files,
                    display_name: entry.display_name.clone(),
                    current_file_bytes: finished,
                    current_file_size: finished,
                    ..DownloadProgress::default()
                });
            }
            FilePlan::Fetch { resume_from } => tasks.push(FileTask {
                global_idx: i,
                entry,
                remote_size,
                resume_from,
            }),
        }
    }

    // Phase 2: download only what's missing
    // bytes_done / bytes_total tracks only the actual download work in this
    // session — pre-existing bytes are excluded so the ring goes 0 → 100 %
    // cleanly without the 100 → 65 % regression caused by skipped files.
    let mut bytes_total: u64 = tasks.iter().map(FileTask::planned_bytes).sum();
    let mut bytes_done: u64 = 0;

    for task in &tasks {
        // The answer to the GET can differ from the plan (unknown size, no resume), so
        // the total is corrected with what this request really delivers.
        let other_files = bytes_total - task.planned_bytes();
        let done_before = bytes_done;
        let mut progress = DownloadProgress {
            file_index: task.global_idx,
            total_files,
            display_name: task.entry.display_name.clone(),
            bytes_done,
            bytes_total,
            current_file_bytes: task.resume_from,
            current_file_size: task.remote_size.unwrap_or(0),
            is_complete: false,
            error: None,
        };

        let result = fetch_file(task, cancel, |t| {
            progress.bytes_done = done_before + t.fetched;
            progress.bytes_total = other_files + t.to_fetch;
            progress.current_file_bytes = t.file_bytes;
            progress.current_file_size = t.file_size;
            tx.send(progress.clone()).is_ok()
        });

        if let Err(e) = result {
            progress.error = Some(e);
            let _ = tx.send(progress);
            return;
        }
        bytes_done = progress.bytes_done;
        bytes_total = progress.bytes_total;
    }

    let _ = tx.send(DownloadProgress {
        file_index: total_files.saturating_sub(1),
        total_files,
        display_name: "All files ready".to_string(),
        bytes_done,
        bytes_total,
        is_complete: true,
        ..DownloadProgress::default()
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;

    /// How the test server misbehaves.
    #[derive(Clone, Copy, Default)]
    struct Quirks {
        head_fails: bool,
        get_fails: bool,
        ignores_range: bool,
        /// Close the connection after this many body bytes.
        drops_after: Option<usize>,
    }

    fn respond(mut stream: TcpStream, body: &[u8], quirks: Quirks) {
        let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
        let request = lines.next().unwrap().unwrap();
        let mut start = 0usize;
        for line in lines.map(|l| l.unwrap()).take_while(|l| !l.is_empty()) {
            let line = line.to_ascii_lowercase();
            if let Some(range) = line.strip_prefix("range: bytes=") {
                start = range.trim_end_matches('-').parse().unwrap();
            }
        }

        let is_head = request.starts_with("HEAD");
        if (is_head && quirks.head_fails) || (!is_head && quirks.get_fails) {
            let _ = stream.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let status = if start > 0 && !quirks.ignores_range {
            "206 Partial Content"
        } else {
            start = 0;
            "200 OK"
        };
        let body = &body[start..];
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        if !is_head {
            let sent = quirks.drops_after.unwrap_or(body.len()).min(body.len());
            let _ = stream.write_all(&body[..sent]);
        }
    }

    /// A tile directory plus a local server that offers one file.
    struct Fixture {
        dir: PathBuf,
        entry: DownloadEntry,
    }

    impl Fixture {
        fn new(body: &[u8], quirks: Quirks) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "dem_renderer_dl_{}_{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/tile.tif", listener.local_addr().unwrap());
            let body = body.to_vec();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    respond(stream.unwrap(), &body, quirks);
                }
            });
            Fixture {
                entry: DownloadEntry {
                    url,
                    dest_path: dir.join("tile.tif"),
                    display_name: "tile.tif".to_string(),
                },
                dir,
            }
        }

        fn with_finished(self, data: &[u8]) -> Self {
            std::fs::write(&self.entry.dest_path, data).unwrap();
            self
        }

        fn with_partial(self, data: &[u8]) -> Self {
            std::fs::write(partial_path(&self.entry.dest_path), data).unwrap();
            self
        }

        /// Run the download and return the last progress message.
        fn run(&self) -> DownloadProgress {
            let (tx, rx) = mpsc::channel();
            run_download(
                std::slice::from_ref(&self.entry),
                &tx,
                &AtomicBool::new(false),
            );
            rx.try_iter().last().unwrap()
        }

        fn finished(&self) -> Option<Vec<u8>> {
            std::fs::read(&self.entry.dest_path).ok()
        }

        fn partial(&self) -> Option<Vec<u8>> {
            std::fs::read(partial_path(&self.entry.dest_path)).ok()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const TILE: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

    #[test]
    fn plan_keeps_finished_files_and_resumes_partial_ones() {
        use FilePlan::*;
        assert_eq!(plan_file(100, 0, Some(100)), Keep);
        assert_eq!(plan_file(100, 0, None), Keep, "size unknown: keep");
        assert_eq!(plan_file(0, 0, Some(100)), Fetch { resume_from: 0 });
        assert_eq!(plan_file(0, 40, Some(100)), Fetch { resume_from: 40 });
        assert_eq!(plan_file(0, 40, None), Fetch { resume_from: 40 });
        assert_eq!(plan_file(0, 140, Some(100)), Fetch { resume_from: 0 });
        assert_eq!(plan_file(90, 0, Some(100)), Fetch { resume_from: 0 });
    }

    #[test]
    fn server_outage_leaves_a_finished_tile_alone() {
        let quirks = Quirks {
            head_fails: true,
            get_fails: true,
            ..Quirks::default()
        };
        let fx = Fixture::new(TILE, quirks).with_finished(TILE);
        assert!(fx.run().is_complete);
        assert_eq!(fx.finished().as_deref(), Some(TILE));
    }

    #[test]
    fn failed_update_leaves_the_old_tile_alone() {
        // The server announces a different size, then the download itself fails.
        let quirks = Quirks {
            get_fails: true,
            ..Quirks::default()
        };
        let fx = Fixture::new(TILE, quirks).with_finished(b"older tile");
        assert!(fx.run().error.is_some());
        assert_eq!(fx.finished().as_deref(), Some(&b"older tile"[..]));
    }

    #[test]
    fn fresh_download_ends_up_in_place() {
        let fx = Fixture::new(TILE, Quirks::default());
        let last = fx.run();
        assert!(last.is_complete);
        assert_eq!((last.bytes_done, last.bytes_total), (36, 36));
        assert_eq!(fx.finished().as_deref(), Some(TILE));
        assert_eq!(fx.partial(), None);
    }

    #[test]
    fn dropped_connection_keeps_the_partial_and_the_next_run_resumes_it() {
        let quirks = Quirks {
            drops_after: Some(10),
            ..Quirks::default()
        };
        let fx = Fixture::new(TILE, quirks);
        assert!(fx.run().error.is_some());
        assert_eq!(fx.finished(), None, "a cut-off file must not look finished");
        assert_eq!(fx.partial().as_deref(), Some(&TILE[..10]));

        let fx = Fixture::new(TILE, Quirks::default()).with_partial(&TILE[..10]);
        let last = fx.run();
        assert!(last.is_complete);
        assert_eq!(last.bytes_done, 26, "only the missing bytes are fetched");
        assert_eq!(fx.finished().as_deref(), Some(TILE));
    }

    #[test]
    fn server_without_range_support_restarts_instead_of_appending() {
        let quirks = Quirks {
            ignores_range: true,
            ..Quirks::default()
        };
        let fx = Fixture::new(TILE, quirks).with_partial(&TILE[..10]);
        assert!(fx.run().is_complete);
        assert_eq!(fx.finished().as_deref(), Some(TILE));
    }

    #[test]
    fn download_works_when_the_size_is_unknown_up_front() {
        let quirks = Quirks {
            head_fails: true,
            ..Quirks::default()
        };
        let fx = Fixture::new(TILE, quirks);
        assert!(fx.run().is_complete);
        assert_eq!(fx.finished().as_deref(), Some(TILE));
    }

    #[test]
    fn fully_downloaded_partial_only_needs_the_rename() {
        let fx = Fixture::new(TILE, Quirks::default()).with_partial(TILE);
        assert!(fx.run().is_complete);
        assert_eq!(fx.finished().as_deref(), Some(TILE));
    }
}
