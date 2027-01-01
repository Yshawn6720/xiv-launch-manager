//! 準備好衛月後清掉沒人用的舊版本（protocols §1.5「舊版清理」）。goatcorp 平均一兩週就換一版 assets，不清會一直累積。
//!
//! 每個來源的本體、assets 與 .NET runtime 各留最新 [`KEEP`] 版（舊的那版供下次更新沿用檔案），以及這次準備好的、設定檔
//! 固定使用的、繁中服固定使用的 runtime。有遊戲在執行，或讀不到執行紀錄而無法確定時，整個不清。只認得出版本格式的
//! 資料夾才清，其他（例如衛月自己建的 `assets/<source>/local`）不動。

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::install;
use super::{PreparedDalamud, dated_tag, goatcorp, numeric_segments, profiles_in_use, running_accounts, yanmucorp};
use crate::error::AppResult;
use crate::store::{self, AppPaths, DalamudChannel, YanmucorpVersion};

const KEEP: usize = 2;

/// 把可清的舊版本移到暫存，回傳移開的資料夾，由呼叫端刪除（可能有上 GB）。只能在 app-wide mutex 內呼叫。
pub fn retire_old_versions(paths: &AppPaths, prepared: &PreparedDalamud) -> AppResult<Vec<PathBuf>> {
    let config = store::load_config(paths)?;
    if !running_accounts(paths)?.is_empty() || !profiles_in_use(paths, &config.profiles)?.is_empty() {
        return Ok(Vec::new());
    }
    let mut keep = BTreeSet::from([
        prepared.injector_dir.clone(),
        prepared.runtime_dir.clone(),
        prepared.assets_dir.clone(),
        paths.runtime_dir(yanmucorp::RUNTIME_VERSION),
    ]);
    for profile in &config.profiles {
        match &profile.channel {
            DalamudChannel::Yanmucorp { version: YanmucorpVersion::Pinned { tag } } => {
                keep.insert(paths.dalamud_dir(yanmucorp::SOURCE, tag));
            }
            DalamudChannel::Yanmucorp { version: YanmucorpVersion::Latest } | DalamudChannel::Goatcorp => {}
        }
    }

    let tag_segments = |name: &str| dated_tag(name).then(|| numeric_segments(&name.replace('-', "."))).flatten();
    let mut old = old_versions(&paths.dalamud_dir(goatcorp::SOURCE, ""), numeric_segments);
    old.extend(old_versions(&paths.dalamud_dir(yanmucorp::SOURCE, ""), tag_segments));
    old.extend(old_versions(&paths.assets_dir(goatcorp::SOURCE, ""), numeric_segments));
    old.extend(old_versions(&paths.assets_dir(yanmucorp::SOURCE, ""), numeric_segments));
    old.extend(old_versions(&paths.runtime_dir(""), numeric_segments));
    Ok(old
        .into_iter()
        .filter(|dir| !keep.contains(dir))
        // 移不開＝還有程式開著裡面的檔，這次就留著。
        .filter_map(|dir| install::move_aside(paths, &dir).ok())
        .collect())
}

/// `parent` 底下除了最新 [`KEEP`] 版以外的版本資料夾。讀不到就沒有可清的。
fn old_versions(parent: &Path, version: impl Fn(&str) -> Option<Vec<u64>>) -> Vec<PathBuf> {
    let mut found: Vec<(Vec<u64>, PathBuf)> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name();
            Some((version(name.to_str()?)?, parent.join(name)))
        })
        .collect();
    found.sort_unstable_by(|a, b| b.cmp(a));
    found.into_iter().skip(KEEP).map(|(_, dir)| dir).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dalamud::{InjectMode, mark_account_running, process_identity};

    /// 裝了多個版本、目前登入用最新版的一般玩家。
    fn fixture(root: &Path) -> (AppPaths, PreparedDalamud) {
        let paths = AppPaths::new(root.to_path_buf());
        for v in ["15.0.3.6", "15.0.5.0", "15.0.10.0", "15.0.9.0"] {
            fs::create_dir_all(paths.dalamud_dir("goatcorp", v)).unwrap();
        }
        for v in ["26-07-28-01", "26-09-28-01", "26-10-03-01", "26-11-01-01"] {
            fs::create_dir_all(paths.dalamud_dir("yanmucorp", v)).unwrap();
        }
        for v in ["99", "444", "459", "461", "local"] {
            fs::create_dir_all(paths.assets_dir("goatcorp", v)).unwrap();
        }
        for v in ["9.0.11", "10.0.0", "10.0.14", "10.0.20"] {
            fs::create_dir_all(paths.runtime_dir(v)).unwrap();
        }
        let config = serde_json::json!({
            "games": {},
            "accounts": [],
            "profiles": [
                {"id": "p", "name": "p", "injectionDelayMs": 0,
                 "channel": {"source": "yanmucorp", "version": {"kind": "pinned", "tag": "26-07-28-01"}}}
            ]
        });
        fs::write(paths.config_file(), config.to_string()).unwrap();
        let prepared = PreparedDalamud {
            injector_dir: paths.dalamud_dir("goatcorp", "15.0.10.0"),
            runtime_dir: paths.runtime_dir("10.0.20"),
            assets_dir: paths.assets_dir("goatcorp", "461"),
            version: "15.0.10.0".into(),
            inject_mode: InjectMode::Launch,
            checked_game_version: None,
            downloaded: false,
        };
        (paths, prepared)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[test]
    fn keeps_newest_two_current_and_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, prepared) = fixture(dir.path());

        let retired = retire_old_versions(&paths, &prepared).unwrap();

        assert_eq!(retired.len(), 6);
        assert_eq!(names(&paths.dalamud_dir("goatcorp", "")), ["15.0.10.0", "15.0.9.0"]);
        assert_eq!(names(&paths.dalamud_dir("yanmucorp", "")), ["26-07-28-01", "26-10-03-01", "26-11-01-01"]);
        assert_eq!(names(&paths.assets_dir("goatcorp", "")), ["459", "461", "local"]);
        assert_eq!(names(&paths.runtime_dir("")), ["10.0.14", "10.0.20", "9.0.11"]);
        assert!(retire_old_versions(&paths, &prepared).unwrap().is_empty(), "第二次沒有可清的");
    }

    /// 重新下載回來的舊版（上游撤回新版）正在用，不因為比較舊就清掉。
    #[test]
    fn keeps_the_version_in_use_even_when_it_is_older() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, mut prepared) = fixture(dir.path());
        prepared.injector_dir = paths.dalamud_dir("goatcorp", "15.0.3.6");
        prepared.assets_dir = paths.assets_dir("goatcorp", "99");
        retire_old_versions(&paths, &prepared).unwrap();
        assert!(prepared.injector_dir.is_dir() && prepared.assets_dir.is_dir());
    }

    #[test]
    fn nothing_is_removed_while_a_game_runs_or_records_are_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, prepared) = fixture(dir.path());
        let me = process_identity(std::process::id()).unwrap().unwrap();
        mark_account_running(&paths, "a", &me).unwrap();
        assert!(retire_old_versions(&paths, &prepared).unwrap().is_empty());

        fs::write(paths.accounts_running_file(), b"{broken").unwrap();
        assert!(retire_old_versions(&paths, &prepared).is_err());
        assert_eq!(names(&paths.assets_dir("goatcorp", "")).len(), 5);
    }
}
