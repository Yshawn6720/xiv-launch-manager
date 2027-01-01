import { getVersion } from "@tauri-apps/api/app";
import { listen } from "@tauri-apps/api/event";
import {
  api,
  installProgressId,
  CLOSE_BLOCKED_EVENT,
  GAME_EXITED_EARLY_EVENT,
  PROGRESS_EVENT,
  type GameExitedEarlyPayload,
  type ProgressPayload,
} from "./api";
import { setActData } from "./act";
import { applyTheme, config, errorText, h, runsActive, say, setConfig, setDetected } from "./app";
import { backgroundUpdateCheck, paintAppUpdate, UPDATE_CHECK_TICK_MS, versionButton } from "./app-update";
import { renderCharacters, setCharacters } from "./characters";
import { installing, installProgress } from "./dalamud";
import { renderExtensions } from "./extensions";
import { refreshExtensionUpdates, setExtensionUpdateActSettings } from "./extension-updates";
import { autoCheckTwGameUpdate, setPatchState } from "./game-update";
import {
  focusLoginStart,
  paintLaunchProgress,
  refreshServerStatus,
  refreshStaleServerStatus,
  remember,
  renderLogin,
  showsLoginFailure,
  stopOtpPreview,
} from "./login";
import { paintProgress, progressState } from "./progress";
import { paintRunningStatus, refreshRunningStatus } from "./running-status";
import { rememberEarlyExit } from "./running-sync";
import { renderSettings } from "./settings";

// ---------- 主流程 ----------

export let currentTab = "login";

const stateWarnings = document.getElementById("state-warnings");

/** 輔助狀態讀不到時的常駐說明（各分頁上方）；內容沒變就不動 DOM，讀屏器不重唸。 */
function paintStateWarnings(warnings: readonly string[]): void {
  if (!stateWarnings || stateWarnings.dataset.text === warnings.join("\n")) return;
  stateWarnings.dataset.text = warnings.join("\n");
  stateWarnings.replaceChildren(...warnings.map((w) => h("p", {}, w)));
  stateWarnings.hidden = warnings.length === 0;
}

export async function render(): Promise<void> {
  // 與設定並行偵測舊資料、讀更新狀態、ACT 設定與 ACT 連動狀態（已下載的 Dalamud 隨設定一起回傳）；失敗只顯示訊息，不擋其他繪製。
  const detecting = api.detectDalamudData().then(
    (list) => list,
    (e: unknown) => {
      say(errorText(e), "error");
      return null;
    },
  );
  const patching = api.getPatchState().then(
    (s) => s,
    (e: unknown) => {
      say(errorText(e), "error");
      return null;
    },
  );
  const acting = api.getActSettings().then(
    (s) => s,
    (e: unknown) => {
      say(errorText(e), "error");
      return null;
    },
  );
  const linking = api.getActLinkStatus().then(
    (s) => s,
    (e: unknown) => {
      say(errorText(e), "error");
      return null;
    },
  );
  const choosing = api.listActChoices().then(
    (list) => list,
    (e: unknown) => {
      say(errorText(e), "error");
      return null;
    },
  );
  // 角色只在「角色」分頁讀取（要掃兩服的角色資料夾與備份）；切到該分頁時 showTab() 會重繪。
  const listingCharacters =
    currentTab === "characters"
      ? api.listCharacters().then(
          (list) => list,
          (e: unknown) => {
            say(errorText(e), "error");
            return null;
          },
        )
      : null;
  try {
    setConfig(await api.getConfig());
  } catch (e) {
    say(errorText(e), "error");
    return;
  }
  applyTheme(config.ui.theme);
  paintStateWarnings(config.warnings);
  setDetected(await detecting);
  setPatchState(await patching);
  const act = await acting;
  setActData(act, await linking, await choosing);
  setExtensionUpdateActSettings(act);
  renderLogin();
  renderExtensions();
  renderSettings();
  if (listingCharacters) {
    setCharacters(await listingCharacters);
    renderCharacters();
  }
  paintAppUpdate();
  if (currentTab === "login") refreshServerStatus();
  refreshExtensionUpdates();
  // 帳號名稱可能改了，先用上次的結果重畫；每個動作（含登入啟動、開啟 ACT）結束後 run() 都會重繪，這裡順便重查。
  paintRunningStatus();
  refreshRunningStatus();
}

/** 切換分頁並重繪。 */
export async function showTab(tab: string): Promise<void> {
  currentTab = tab;
  // 離開登入頁立即停掉 OTP 預覽；不必等 render() 取完設定。
  if (tab !== "login") stopOtpPreview();
  document.querySelectorAll<HTMLButtonElement>("nav button").forEach((b) => {
    const active = b.dataset.tab === tab;
    b.classList.toggle("active", active);
    if (active) b.setAttribute("aria-current", "page");
    else b.removeAttribute("aria-current");
  });
  document.querySelectorAll<HTMLElement>("main > section").forEach((s) => {
    s.hidden = s.id !== `tab-${tab}`;
  });
  // main 是捲動容器；換分頁從頂端開始。
  document.querySelector("main")?.scrollTo(0, 0);
  await render();
}

document.querySelectorAll<HTMLButtonElement>("nav button").forEach((button) => {
  button.addEventListener("click", () => void showTab(button.dataset.tab ?? "login"));
});

void listen<ProgressPayload>(PROGRESS_EVENT, (event) => {
  const p = event.payload;
  if (paintLaunchProgress(p)) return;
  if (installing && p.accountId === installProgressId(installing.region)) {
    installing.progress = progressState(p);
    if (installProgress) paintProgress(installProgress, installing.progress);
  }
  // 其他事件（例如取消後晚到的）已沒有對應的畫面，略過。
});

// 後端已撤銷執行狀態並叫回視窗；同一則失敗只在登入面板或訊息列顯示。
void listen<GameExitedEarlyPayload>(GAME_EXITED_EARLY_EVENT, (event) => {
  const { accountId, pid, message: text } = event.payload;
  rememberEarlyExit(pid, text);
  remember(accountId, text, false);
  refreshRunningStatus();
  if (runsActive > 0) return;
  if (!showsLoginFailure(accountId)) say(text, "error");
  renderLogin();
});

void listen(CLOSE_BLOCKED_EVENT, () => {
  say("正在套用遊戲更新，現在關閉會弄壞遊戲檔；請等套用完成再關", "error");
});

void render().then(() => {
  focusLoginStart();
  // 啟動後查一次台服遊戲更新（已設定台服遊戲路徑時）；查到的更新只顯示，不自動下載。
  autoCheckTwGameUpdate();
});

// 標題列的程式版本：每次啟動取一次，不會變。版本號本身就是「檢查更新」按鈕；讀不到版本時改顯示「檢查更新」。
void getVersion().then(
  (ver) => {
    versionButton.textContent = `v${ver}`;
    versionButton.setAttribute("aria-label", `v${ver}，檢查更新`);
    versionButton.hidden = false;
  },
  (e: unknown) => {
    versionButton.textContent = "檢查更新";
    versionButton.hidden = false;
    say(`讀取程式版本失敗：${errorText(e)}`, "error");
  },
);

// 啟動時查一次，之後定期與視窗重新取得焦點時，距上次超過間隔才再查。
backgroundUpdateCheck();
window.setInterval(backgroundUpdateCheck, UPDATE_CHECK_TICK_MS);
window.addEventListener("focus", backgroundUpdateCheck);
window.setInterval(refreshExtensionUpdates, UPDATE_CHECK_TICK_MS);
window.addEventListener("focus", refreshExtensionUpdates);
// 維修中掛著本程式等開機：切回視窗就看得到目前的狀態。
window.addEventListener("focus", () => {
  if (currentTab === "login") refreshStaleServerStatus();
});
