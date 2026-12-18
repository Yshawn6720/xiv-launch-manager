//! 衛月 assets（protocols §1.5、§2.5），兩來源共用 → `assets/<source>/<version>/`。
//!
//! 格式相同、大小寫不同（2026-10-12 實測）：kamori Asset Meta 為 camelCase 且部分 `hash` 為 null；
//! yanmucorp `assetCN.json` 為 PascalCase 且沒有 `PackageUrl`。所以一律逐檔下載 `url`，
//! 有 hash 的以 SHA1 核對，沒有 hash 的只能要求檔案存在。

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use super::install::{self, CancelToken, HashAlgo, ProgressFn, Staging};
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

impl AssetMeta {
    fn expected(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.assets.iter().map(|a| {
            let hash = a.hash.as_deref().map(|h| accepted_hash(&a.file_name, h));
            (a.file_name.as_str(), hash)
        })
    }
}

/// 確保 `meta_url` 指定版本的 assets 已安裝；已提交的版本依清單重核，不符才重裝。
pub async fn ensure(
    client: &reqwest::Client,
    paths: &AppPaths,
    source: &str,
    meta_url: &str,
    progress: &ProgressFn,
    cancel: &CancelToken,
) -> AppResult<PathBuf> {
    let meta: AssetMeta = cancel
        .race(install::fetch_json(client.get(meta_url), "Dalamud assets 清單"))
        .await?;
    // 檔名會變成本機路徑；空清單會讓核對無條件通過。
    if meta.assets.is_empty()
        || meta
            .assets
            .iter()
            .any(|a| install::safe_relative_path(&a.file_name).is_none())
    {
        return Err(AppError::protocol("Dalamud assets 清單"));
    }
    let meta = Arc::new(meta);
    let target = paths.assets_dir(source, &meta.version.to_string());

    if target.is_dir() {
        let (dir, list) = (target.clone(), Arc::clone(&meta));
        let complete = install::run_blocking("核對 Dalamud assets", move || {
            install::still_complete(install::verify_files(&dir, list.expected(), HashAlgo::Sha1))
        })
        .await?;
        if complete {
            return Ok(target);
        }
    }

    let staging = Staging::create(paths, "assets")?;
    let content = staging.path().join("content");
    let total = meta.assets.len();
    for (index, asset) in meta.assets.iter().enumerate() {
        let rel = install::safe_relative_path(&asset.file_name)
            .ok_or_else(|| AppError::protocol("Dalamud assets 清單"))?;
        let stage = format!("下載 Dalamud assets（{}/{total}）{}", index + 1, asset.file_name);
        download_asset(client, &asset.url, &content.join(rel), &stage, progress, cancel).await?;
    }

    install::report(progress, "核對 Dalamud assets", 0, None);
    let paths_owned = paths.clone();
    let target_owned = target.clone();
    let cancel = cancel.clone();
    install::run_blocking("安裝 Dalamud assets", move || {
        cancel.check()?;
        install::verify_files(&content, meta.expected(), HashAlgo::Sha1)?;
        cancel.check()?;
        staging.commit(&paths_owned, &content, &target_owned)
    })
    .await?;
    Ok(target)
}

const BACKOFF: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];

fn connection_reset(err: &reqwest::Error) -> bool {
    let mut cause = err.source();
    while let Some(e) = cause {
        if let Some(io) = e.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::ConnectionReset
        {
            return true;
        }
        cause = e.source();
    }
    false
}

// 只重試尚未取得標頭的 GET（含轉址），不重跑前面的檔案或已開始寫入的分段。
async fn download_asset(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    stage: &str,
    progress: &ProgressFn,
    cancel: &CancelToken,
) -> AppResult<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| AppError::io("建立下載目錄", e))?;
    }
    install::report(progress, stage, 0, None);
    let mut retries = 0;
    let mut fallback = false;
    loop {
        let response = cancel
            .race(async {
                Ok(client
                    .get(url)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status))
            })
            .await?;
        let response = match response {
            Ok(response) => response,
            Err(err) => {
                let reset = connection_reset(&err);
                let temporary = err.is_timeout() || reset || err.status().is_some_and(|s| s.is_server_error());
                if !fallback
                    && temporary
                    && let Some(&delay) = BACKOFF.get(retries)
                {
                    retries += 1;
                    install::report(progress, &format!("{stage}：重試 {retries}/{}", BACKOFF.len()), 0, None);
                    cancel
                        .race(async {
                            tokio::time::sleep(delay).await;
                            Ok(())
                        })
                        .await?;
                    continue;
                }
                let phase = if err.is_connect() { "連線" } else { "等回應" };
                let reason = if let Some(status) = err.status() {
                    format!("HTTP {}", status.as_u16())
                } else if err.is_timeout() {
                    "逾時".into()
                } else if reset {
                    "連線重設".into()
                } else {
                    "請求失敗".into()
                };
                return Err(AppError::Install {
                    context: format!("{stage}：{phase}，{reason}，已重試 {retries} 次"),
                });
            }
        };
        let result = if fallback {
            install::stream_to_file(response, dest, stage, progress, cancel)
                .await
                .map(Some)
        } else {
            install::transfer(client, response, dest, stage, progress, cancel).await
        };
        match result {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => fallback = true,
            Err(AppError::Network { message, .. }) => {
                return Err(AppError::Install {
                    context: format!("{stage}：下載中斷，已重試 {retries} 次（{message}）"),
                });
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;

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
                let Some(request) = lines.next() else { break };
                let request = request.unwrap();
                let path = request.split_whitespace().nth(1).unwrap();
                for line in lines {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                let body = match path {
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
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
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
        drop(TcpStream::connect(addr).unwrap());
        let (attempts, before_third) = server.join().unwrap();
        eprintln!("before third GET: {before_third}; attempts={attempts}; result={result:?}");
        assert!(before_third.contains("3/34"));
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
            (Fault::Truncate, "中斷", 1, "下載中"),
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
}
