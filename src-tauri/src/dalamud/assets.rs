//! 衛月 assets（protocols §1.5、§2.5），兩來源共用 → `assets/<source>/<version>/`。
//!
//! 格式相同、大小寫不同（2026-10-12 實測）：kamori Asset Meta 為 camelCase 且部分 `hash` 為 null；
//! yanmucorp `assetCN.json` 為 PascalCase 且沒有 `PackageUrl`。所以一律逐檔下載 `url`，
//! 有 hash 的以 SHA1 核對，沒有 hash 的只能要求檔案存在。
//!
//! 版本號一變，多半只換幾個檔：本機已有內容相同的檔（同一版沒壞的、其他版本的、上次中斷前下載好的）就複製
//! 沿用，只下載其餘的。沿用一定要核對過內容：清單 hash，沒有就用 kamori 網址尾段的 SHA-256，兩者都沒有就重新下載。
//! 中斷時已下載的檔留在 `staging/assets-<source>-*`，供下次沿用。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde::Deserialize;
use tokio::sync::Semaphore;

use super::install::{self, BACKOFF, CancelToken, HashAlgo, ProgressFn, SendFailure, Staging};
use crate::error::{AppError, AppResult};
use crate::store::AppPaths;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetMeta {
    #[serde(alias = "Version")]
    version: u64,
    #[serde(alias = "Assets")]
    assets: Vec<AssetEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetEntry {
    #[serde(alias = "Url")]
    url: String,
    #[serde(alias = "FileName")]
    file_name: String,
    #[serde(alias = "Hash", default)]
    hash: Option<String>,
}

/// 上游清單已知過期的 hash：（檔名, 清單宣告值, 接受值）。只有檔名與宣告值都相符才替換，
/// 清單一更新就自動失效；鏡像檔案再變動則照常核對失敗。替換值是 2026-10-12 實測下載結果。
/// yanmucorp assetCN.json 的這個字型放在 USTC CTAN 鏡像，與清單不同源，hash 是真正的信任錨，
/// 所以釘死單一實測值，不放寬成「不符就接受」。
const KNOWN_DRIFT: &[(&str, &str, &str)] = &[(
    "UIRes/NotoSansCJKsc-Medium.otf",
    "C8AC9E680749BF31536971BC51DB257DDBAF3E68",
    "55A035F929EC089979A886AC98D92B3527B8FF38",
)];

fn accepted_hash<'a>(file_name: &str, declared: &'a str) -> &'a str {
    KNOWN_DRIFT
        .iter()
        .find(|(name, stale, _)| *name == file_name && stale.eq_ignore_ascii_case(declared))
        .map_or(declared, |(_, _, actual)| actual)
}

impl AssetEntry {
    /// 判斷本機的檔案能不能沿用的依據；`None`＝沒有依據，一律重新下載。
    fn digest(&self) -> Option<(HashAlgo, &str)> {
        match self.hash.as_deref() {
            Some(hash) => Some((HashAlgo::Sha1, accepted_hash(&self.file_name, hash))),
            None => url_sha256(&self.url).map(|hash| (HashAlgo::Sha256, hash)),
        }
    }
}

/// kamori 的檔案網址尾段就是檔案內容的 SHA-256（`File/Get/<64 hex>`，protocols §1.5）。只用來認出可沿用的檔，
/// 下載後不拿它擋：上游改網址格式時不能讓所有人都下載失敗。
fn url_sha256(url: &str) -> Option<&str> {
    let tail = url.rsplit('/').next()?;
    (tail.len() == 64 && tail.bytes().all(|b| b.is_ascii_hexdigit())).then_some(tail)
}

impl AssetMeta {
    fn expected(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.assets.iter().map(|a| {
            let hash = a.hash.as_deref().map(|h| accepted_hash(&a.file_name, h));
            (a.file_name.as_str(), hash)
        })
    }
}

/// 確保 `meta_url` 指定版本的 assets 已安裝；已提交的版本依清單重核，不符才重裝，且只下載本機沒有的檔。
pub async fn ensure(
    client: &reqwest::Client,
    paths: &AppPaths,
    source: &str,
    meta_url: &str,
    progress: &ProgressFn<'_>,
    cancel: &CancelToken,
) -> AppResult<PathBuf> {
    let meta: AssetMeta = cancel
        .race(install::fetch_json(client.get(meta_url), "Dalamud 資源清單"))
        .await?;
    // 檔名會變成本機路徑；空清單會讓核對無條件通過。
    if meta.assets.is_empty()
        || meta
            .assets
            .iter()
            .any(|a| install::safe_relative_path(&a.file_name).is_none())
    {
        return Err(AppError::protocol("Dalamud 資源清單"));
    }
    let meta = Arc::new(meta);
    let target = paths.assets_dir(source, &meta.version.to_string());

    if target.is_dir() {
        let (dir, list) = (target.clone(), Arc::clone(&meta));
        let complete = install::run_blocking("核對 Dalamud 資源", move || {
            install::still_complete(install::verify_files(&dir, list.expected(), HashAlgo::Sha1))
        })
        .await?;
        if complete {
            return Ok(target);
        }
    }

    install::report(progress, "核對可沿用的 Dalamud 資源", 0, None);
    let label = format!("{}{source}", install::RESUMABLE_PREFIX);
    let partials = install::resumable_dirs(paths, &label);
    let staging = Staging::create_resumable(paths, &label)?;
    let content = staging.path().join("content");
    let missing = {
        let sources = reuse_sources(&partials, &target);
        let (list, content, cancel) = (Arc::clone(&meta), content.clone(), cancel.clone());
        install::run_blocking("沿用 Dalamud 資源", move || {
            let missing = copy_reusable(&list, &content, &sources, &cancel)?;
            // 上次中斷留下的檔，能用的都已複製過來。
            for dir in &partials {
                install::remove_best_effort(dir);
            }
            Ok(missing)
        })
        .await?
    };
    Batch::new(client, &meta, &missing, &content, progress, cancel).run().await?;

    install::report(progress, "核對 Dalamud 資源", 0, None);
    let paths_owned = paths.clone();
    let target_owned = target.clone();
    let cancel = cancel.clone();
    install::run_blocking("安裝 Dalamud 資源", move || {
        cancel.check()?;
        install::verify_files(&content, meta.expected(), HashAlgo::Sha1)?;
        cancel.check()?;
        staging.commit(&paths_owned, &content, &target_owned)
    })
    .await?;
    Ok(target)
}

/// 可能有相同檔案的資料夾，依最可能命中的順序：上次中斷留下的、這一版（核對不過，多半只壞一兩個檔）、其他版本新到舊。
fn reuse_sources(partials: &[PathBuf], target: &Path) -> Vec<PathBuf> {
    // 讀不到就當成沒有可沿用的，照常下載。
    let mut versions: Vec<(u64, PathBuf)> = target
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().to_str()?.parse().ok()?, e.path())))
        .filter(|(_, path)| path != target)
        .collect();
    versions.sort_unstable_by(|a, b| b.cmp(a));
    partials
        .iter()
        .map(|dir| dir.join("content"))
        .chain([target.to_path_buf()])
        .chain(versions.into_iter().map(|(_, path)| path))
        .collect()
}

/// 把 `sources` 裡內容相符的檔複製到 `content`，回傳仍要下載的清單索引。用複製而不是 hard link：各版本互不相干，
/// 其中一版的檔案被改壞或刪掉，不影響其他版。
fn copy_reusable(
    meta: &AssetMeta,
    content: &Path,
    sources: &[PathBuf],
    cancel: &CancelToken,
) -> AppResult<Vec<usize>> {
    let mut missing = Vec::new();
    for (index, asset) in meta.assets.iter().enumerate() {
        cancel.check()?;
        let rel = install::safe_relative_path(&asset.file_name)
            .ok_or_else(|| AppError::protocol("Dalamud 資源清單"))?;
        let dest = content.join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| AppError::io("建立下載目錄", e))?;
        }
        // 讀不到或複製不成都當成不能沿用，改為下載。
        let reused = asset.digest().is_some_and(|(algo, expected)| {
            sources.iter().map(|dir| dir.join(&rel)).any(|file| {
                install::file_hash(&file, algo).is_ok_and(|hash| hash.eq_ignore_ascii_case(expected))
                    && std::fs::copy(&file, &dest).is_ok()
            })
        });
        if !reused {
            missing.push(index);
        }
    }
    Ok(missing)
}

/// 同時下載的檔數。多半是幾百 KB 以下的小檔，時間幾乎都花在轉址與建立連線的往返；達分段門檻的大檔自己就開
/// 多條連線，一次只下一個。
const WORKERS: usize = 4;

/// 一批要下載的檔案，共用一個進度：第幾個檔、合計多少位元組。
struct Batch<'a> {
    client: &'a reqwest::Client,
    meta: &'a AssetMeta,
    missing: &'a [usize],
    content: &'a Path,
    progress: &'a ProgressFn<'a>,
    cancel: &'a CancelToken,
    next: AtomicUsize,
    finished: AtomicUsize,
    bytes: Vec<AtomicU64>,
    large: Semaphore,
}

impl<'a> Batch<'a> {
    fn new(
        client: &'a reqwest::Client,
        meta: &'a AssetMeta,
        missing: &'a [usize],
        content: &'a Path,
        progress: &'a ProgressFn<'a>,
        cancel: &'a CancelToken,
    ) -> Self {
        Self {
            client,
            meta,
            missing,
            content,
            progress,
            cancel,
            next: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            bytes: missing.iter().map(|_| AtomicU64::new(0)).collect(),
            large: Semaphore::new(1),
        }
    }

    /// 任一檔失敗就整批停下；已下載的留在暫存，下次沿用。
    async fn run(&self) -> AppResult<()> {
        const { assert!(WORKERS == 4) };
        tokio::try_join!(self.work(), self.work(), self.work(), self.work())?;
        Ok(())
    }

    async fn work(&self) -> AppResult<()> {
        loop {
            let slot = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(asset) = self.missing.get(slot).map(|&index| &self.meta.assets[index]) else {
                return Ok(());
            };
            self.download(slot, asset).await?;
            self.finished.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 讓玩家分得出「更新幾個檔」與「整份下載」。
    fn report(&self, note: &str) {
        let total = self.missing.len();
        let current = (self.finished.load(Ordering::Relaxed) + 1).min(total);
        let reused = self.meta.assets.len() - total;
        let stage = if reused == 0 {
            format!("下載 Dalamud 資源（{current}/{total}）{note}")
        } else {
            format!("更新 Dalamud 資源（{current}/{total}，其餘 {reused} 個沿用）{note}")
        };
        let done = self.bytes.iter().map(|b| b.load(Ordering::Relaxed)).sum();
        install::report(self.progress, &stage, done, None);
    }

    /// 連不上、斷線、5xx 只重試這個檔，不重跑其他檔。
    async fn download(&self, slot: usize, asset: &AssetEntry) -> AppResult<()> {
        let rel = install::safe_relative_path(&asset.file_name)
            .ok_or_else(|| AppError::protocol("Dalamud 資源清單"))?;
        let dest = self.content.join(rel);
        // 錯誤訊息用的名稱；畫面上的進度由 report 合計。
        let stage = format!("下載 Dalamud 資源 {}（{}/{}）", asset.file_name, slot + 1, self.missing.len());
        let progress = |p: install::Progress| {
            self.bytes[slot].store(p.done, Ordering::Relaxed);
            self.report("");
        };
        self.report("");
        let mut retries = 0;
        let mut fallback = false;
        let show_retry = |n: usize| self.report(&format!("：重試 {n}/{}", BACKOFF.len()));
        loop {
            let response = self
                .cancel
                .race(async { Ok(install::send_retrying(self.client.get(&asset.url), true, show_retry).await) })
                .await?;
            let response = match response {
                Ok(response) => response,
                Err(SendFailure { error, retries: more }) => {
                    let phase = if error.is_connect() { "連線" } else { "等回應" };
                    let reason = if let Some(status) = error.status() {
                        format!("HTTP {}", status.as_u16())
                    } else if error.is_timeout() {
                        "逾時".into()
                    } else {
                        "連線中斷".into()
                    };
                    return Err(AppError::Install {
                        context: format!("{stage}：{phase}，{reason}，已重試 {} 次", retries + more),
                    });
                }
            };
            let _large = if install::parallel_size(&response).is_some() {
                // 號誌不會關閉；取不到只是少了節流。
                self.cancel.race(async { Ok(self.large.acquire().await.ok()) }).await?
            } else {
                None
            };
            let result = if fallback {
                install::stream_to_file(response, &dest, &stage, &progress, self.cancel)
                    .await
                    .map(Some)
            } else {
                install::transfer(self.client, response, &dest, &stage, &progress, self.cancel).await
            };
            match result {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => fallback = true,
                // 下載到一半斷線：這個檔重來，其他檔不受影響。
                Err(AppError::Network { message, .. }) => {
                    let Some(&delay) = BACKOFF.get(retries) else {
                        return Err(AppError::Install {
                            context: format!("{stage}：下載中斷，已重試 {retries} 次（{message}）"),
                        });
                    };
                    retries += 1;
                    show_retry(retries);
                    self.cancel
                        .race(async {
                            tokio::time::sleep(delay).await;
                            Ok(())
                        })
                        .await?;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::time::Duration;

    enum Fault {
        Timeout(usize),
        Reset,
        Status(u16),
        Truncate,
    }

    // 第三檔經轉址；逾時時保留 socket 不送標頭，不阻擋下一次連線。
    async fn batch(fault: Fault, cancel_on_retry: bool) -> (AppResult<()>, usize) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let assets: Vec<_> = (1..=34)
            .map(|i| {
                serde_json::json!({
                    "url": format!("http://{addr}/{i}"),
                    "fileName": format!("asset-{i}.bin")
                })
            })
            .collect();
        let meta = serde_json::json!({"version": 1, "assets": assets}).to_string();
        let stage = Arc::new(Mutex::new(String::new()));
        let observed = Arc::clone(&stage);
        let runtime = tokio::runtime::Handle::current();
        let server = std::thread::spawn(move || {
            let mut held = Vec::new();
            let mut attempts = 0;
            let mut before_third = String::new();
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut lines = BufReader::new(&socket).lines();
                // 整批失敗時，其他檔案正在建立的連線可能沒送請求就關掉。
                let Some(Ok(request)) = lines.next() else { continue };
                let path = request.split_whitespace().nth(1).unwrap();
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                let body = match path {
                    "/quit" => break,
                    "/meta" => &meta[..],
                    "/3" => {
                        attempts += 1;
                        if attempts == 1 {
                            before_third = observed.lock().unwrap().clone();
                        }
                        write!(socket, "HTTP/1.1 302 Found\r\nLocation: /third\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        continue;
                    }
                    "/third" => match fault {
                        Fault::Reset if attempts == 1 => {
                            let _guard = runtime.enter();
                            socket.set_nonblocking(true).unwrap();
                            tokio::net::TcpStream::from_std(socket)
                                .unwrap()
                                .set_zero_linger()
                                .unwrap();
                            continue;
                        }
                        Fault::Timeout(n) if attempts <= n => {
                            held.push(socket);
                            continue;
                        }
                        Fault::Status(code) => {
                            write!(
                                socket,
                                "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .unwrap();
                            continue;
                        }
                        Fault::Truncate => {
                            write!(
                                socket,
                                "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc"
                            )
                            .unwrap();
                            continue;
                        }
                        Fault::Timeout(_) | Fault::Reset => "3",
                    },
                    _ => &path[1..],
                };
                // 另一檔失敗時這條連線可能已被用戶端關掉。
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
            (attempts, before_third)
        });
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path().into());
        let client = reqwest::Client::builder()
            .no_proxy()
            .read_timeout(Duration::from_millis(250))
            .build()
            .unwrap();
        let cancel = install::DownloadCancel::default();
        let token = cancel.token();
        let progress = move |p: install::Progress| {
            if cancel_on_retry && p.stage.contains("重試") {
                cancel.cancel();
            }
            *stage.lock().unwrap() = p.stage;
        };
        let result = ensure(
            &client,
            &paths,
            "test",
            &format!("http://{addr}/meta"),
            &progress,
            &token,
        )
        .await;
        // 連線池可能留著沒送過請求的連線，不關掉 stub 會一直等它。
        drop(client);
        TcpStream::connect(addr).unwrap().write_all(b"GET /quit HTTP/1.1\r\n\r\n").unwrap();
        // 在別的執行緒等：這個執行緒要繼續跑，連線才會真的關掉。
        let (attempts, before_third) = tokio::task::spawn_blocking(move || server.join()).await.unwrap().unwrap();
        eprintln!("before third GET: {before_third}; attempts={attempts}; result={result:?}");
        // 同時下載幾個檔，第三檔送出時完成數不一定，但畫面上一定看得到總數。
        assert!(before_third.starts_with("下載 Dalamud 資源（") && before_third.contains("/34）"));
        if let Ok(dir) = &result {
            for i in 1..=34 {
                assert_eq!(
                    std::fs::read_to_string(dir.join(format!("asset-{i}.bin"))).unwrap(),
                    i.to_string()
                );
            }
        } else {
            assert!(!paths.assets_dir("test", "1").exists());
        }
        (result.map(|_| ()), attempts)
    }

    #[tokio::test]
    async fn third_asset_recovers_after_two_header_timeouts() {
        let (result, attempts) = batch(Fault::Timeout(2), false).await;
        result.unwrap();
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn reset_restarts_from_original_url() {
        let (result, attempts) = batch(Fault::Reset, false).await;
        result.unwrap();
        assert_eq!(attempts, 2);
    }

    #[tokio::test]
    async fn bounded_retries_explain_failure_and_leave_no_installation() {
        for (fault, cause, attempts, phase) in [
            (Fault::Timeout(3), "逾時", 3, "等回應"),
            (Fault::Status(503), "503", 3, "等回應"),
            (Fault::Status(404), "404", 1, "等回應"),
            (Fault::Truncate, "中斷", 3, "下載中"),
        ] {
            let (result, count) = batch(fault, false).await;
            let message = result.unwrap_err().to_string();
            assert_eq!(count, attempts);
            assert!(
                message.contains("asset-3.bin")
                    && message.contains(phase)
                    && message.contains(cause)
                    && message.contains(&format!("已重試 {} 次", attempts - 1)),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn cancel_during_backoff_stops_before_next_request() {
        let (result, count) = batch(Fault::Status(503), true).await;
        assert!(matches!(result, Err(AppError::Cancelled)));
        assert_eq!(count, 1);
    }

    /// 可換內容的測試來源：依路徑回內容，記錄收到的請求；沒有的路徑回 404。
    struct Source {
        addr: std::net::SocketAddr,
        files: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl Source {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let files = Arc::new(Mutex::new(std::collections::HashMap::<String, Vec<u8>>::new()));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (served, log) = (Arc::clone(&files), Arc::clone(&requests));
            std::thread::spawn(move || {
                for mut socket in listener.incoming().flatten() {
                    let mut lines = BufReader::new(&socket).lines();
                    let Some(Ok(request)) = lines.next() else { continue };
                    while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
                    let path = request.split_whitespace().nth(1).unwrap()[1..].to_string();
                    let body = served.lock().unwrap().get(&path).cloned();
                    log.lock().unwrap().push(path);
                    let status = if body.is_some() { "200 OK" } else { "404 Not Found" };
                    let body = body.unwrap_or_default();
                    let head =
                        format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = socket.write_all(&[head.as_bytes(), &body].concat());
                }
            });
            Self { addr, files, requests }
        }

        /// 發布一版：有 hash 的檔、沒有 hash 但網址帶 SHA-256 的檔，以及兩者都沒有的檔。
        fn publish(&self, version: u64, hashed: &[(&str, &str)], url_hashed: &[(&str, &str)], plain: &[(&str, &str)]) {
            use sha1::Digest;
            let mut files = self.files.lock().unwrap();
            let mut assets = Vec::new();
            let mut add = |name: &str, path: String, hash: Option<String>, body: &str| {
                assets.push(serde_json::json!({"url": format!("http://{}/{path}", self.addr), "fileName": name, "hash": hash}));
                files.insert(path, body.into());
            };
            for (name, body) in hashed {
                add(name, format!("h-{name}"), Some(hex::encode_upper(sha1::Sha1::digest(body))), body);
            }
            for (name, body) in url_hashed {
                add(name, hex::encode_upper(sha2::Sha256::digest(body)), None, body);
            }
            for (name, body) in plain {
                add(name, format!("p-{name}"), None, body);
            }
            let meta = serde_json::json!({"version": version, "assets": assets}).to_string();
            files.insert("meta".into(), meta.into());
        }

        /// 走一次準備，回傳結果、下載的檔（不含清單，排序過）與最後一則下載進度。
        async fn ensure(&self, paths: &AppPaths) -> (AppResult<PathBuf>, Vec<String>, String) {
            self.requests.lock().unwrap().clear();
            let shown = Mutex::new(String::new());
            let progress = |p: install::Progress| {
                if p.stage.contains('（') {
                    *shown.lock().unwrap() = p.stage;
                }
            };
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let cancel = install::DownloadCancel::default();
            let url = format!("http://{}/meta", self.addr);
            let result = ensure(&client, paths, "test", &url, &progress, &cancel.token()).await;
            let mut got: Vec<_> =
                self.requests.lock().unwrap().iter().filter(|p| *p != "meta").cloned().collect();
            got.sort();
            (result, got, shown.into_inner().unwrap())
        }
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    #[tokio::test]
    async fn new_version_downloads_only_what_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path().into());
        let source = Source::start();
        source.publish(1, &[("a", "a1"), ("sub/b", "b1")], &[("c", "c1")], &[("d", "d1")]);
        let (result, got, _) = source.ensure(&paths).await;
        let first = result.unwrap();
        assert_eq!(got.len(), 4);

        let (result, got, _) = source.ensure(&paths).await;
        assert_eq!(result.unwrap(), first);
        assert!(got.is_empty(), "同一版第二次不下載：{got:?}");

        // 換版只改了 a；b 上一版被改壞，不能沿用；d 沒有核對依據，不能沿用。
        source.publish(2, &[("a", "a2"), ("sub/b", "b1")], &[("c", "c1")], &[("d", "d1")]);
        std::fs::write(first.join("sub/b"), "xx").unwrap();
        let (result, got, shown) = source.ensure(&paths).await;
        let second = result.unwrap();
        assert_eq!(got, ["h-a", "h-sub/b", "p-d"]);
        assert!(shown.contains("更新 Dalamud 資源（3/3，其餘 1 個沿用）"), "{shown}");
        assert_eq!(["a", "sub/b", "c", "d"].map(|f| read(&second, f)), ["a2", "b1", "c1", "d1"]);
        assert_eq!(read(&first, "a"), "a1", "舊版不受影響");
    }

    #[tokio::test]
    async fn damaged_same_version_repairs_only_the_damaged_file() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path().into());
        let source = Source::start();
        source.publish(1, &[("a", "a1"), ("b", "b1")], &[("c", "c1")], &[]);
        let dir = source.ensure(&paths).await.0.unwrap();
        std::fs::remove_file(dir.join("b")).unwrap();
        let (result, got, _) = source.ensure(&paths).await;
        assert_eq!(result.unwrap(), dir);
        assert_eq!(got, ["h-b"]);
        assert_eq!(read(&dir, "b"), "b1");
    }

    #[tokio::test]
    async fn interrupted_download_continues_where_it_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = AppPaths::new(tmp.path().into());
        let source = Source::start();
        let files: Vec<(String, String)> = (0..8).map(|i| (format!("f{i}"), format!("body{i}"))).collect();
        let files: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        source.publish(1, &files, &[], &[]);
        let last = source.files.lock().unwrap().remove("h-f7").unwrap();
        let (result, _, _) = source.ensure(&paths).await;
        assert!(result.unwrap_err().to_string().contains("f7"));
        assert!(!paths.assets_dir("test", "1").exists());

        // 下次準備開頭會清暫存；未完成的下載要留著。
        install::purge_stale(&paths);
        source.files.lock().unwrap().insert("h-f7".into(), last);
        let (result, got, _) = source.ensure(&paths).await;
        let dir = result.unwrap();
        assert!(got.contains(&"h-f7".to_string()) && got.len() <= WORKERS, "只補沒下載好的：{got:?}");
        assert!(files.iter().all(|(name, body)| read(&dir, name) == *body));
        assert_eq!(std::fs::read_dir(paths.staging_dir()).unwrap().count(), 0, "成功後不留暫存");
    }
}
