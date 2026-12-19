// Окно просмотра чужого экрана (см. src/screen.rs). Кадры показывает
// screen-view.js — тот же, что у просмотра на телефоне.

const { getCurrentWindow } = window.__TAURI__.window;

const $ = (id) => document.getElementById(id);
const params = new URLSearchParams(location.search);
const peer = Number(params.get("id"));
const name = params.get("name") || "участник";

const titleEl = $("title");
const waitingEl = $("waiting");
const waitingTextEl = $("waiting-text");
const infoEl = $("info");
const canvasEl = $("canvas");
const screenEl = $("screen");
const fullscreenBtn = $("fullscreen");
const stageEl = $("stage");
const barEl = $("bar");

titleEl.textContent = `Экран: ${name}`;
waitingTextEl.textContent = `Жду картинку от ${name}…`;

// ---------------------------------------------------------------------------
// Счётчик кадров в секунду
// ---------------------------------------------------------------------------

const shownTimes = [];
let size = "";

function pruneShown(now) {
  while (shownTimes.length && now - shownTimes[0] >= 1000) shownTimes.shift();
}

function frameShown(width, height) {
  waitingEl.hidden = true;
  const now = performance.now();
  shownTimes.push(now);
  pruneShown(now);
  size = `${width}×${height}`;
}

const fpsTimer = setInterval(() => {
  pruneShown(performance.now());
  if (size) infoEl.textContent = `${size} · ${shownTimes.length} к/с`;
}, 500);

const view = createScreenView({ peer, canvas: canvasEl, img: screenEl, onFrame: frameShown });

// ---------------------------------------------------------------------------
// На весь экран: кнопка, двойной щелчок, F11; выход — Esc.
// ---------------------------------------------------------------------------

const appWindow = getCurrentWindow();

function setFullscreenLabel(full) {
  fullscreenBtn.textContent = full ? "Обычный размер" : "На весь экран";
}

async function toggleFullscreen() {
  try {
    const full = !(await appWindow.isFullscreen());
    await appWindow.setFullscreen(full);
    setFullscreenLabel(full);
  } catch {}
}

fullscreenBtn.addEventListener("click", toggleFullscreen);
stageEl.addEventListener("dblclick", toggleFullscreen);
window.addEventListener("keydown", async (event) => {
  if (event.key === "F11") {
    event.preventDefault();
    toggleFullscreen();
  } else if (event.key === "Escape") {
    try {
      await appWindow.setFullscreen(false);
      setFullscreenLabel(false);
    } catch {}
  }
});

// Панель и курсор прячутся, если мышь не двигается.
let idleTimer = null;
let lastWake = 0;
let chromeHidden = false;
function wake(force = false) {
  const now = performance.now();
  if (!force && !chromeHidden && now - lastWake < 200) return;
  lastWake = now;
  if (chromeHidden) {
    barEl.classList.remove("hidden");
    document.body.classList.remove("idle");
    chromeHidden = false;
  }
  clearTimeout(idleTimer);
  idleTimer = setTimeout(() => {
    if (!waitingEl.hidden) return;
    barEl.classList.add("hidden");
    document.body.classList.add("idle");
    chromeHidden = true;
  }, 2500);
}
window.addEventListener("mousemove", () => wake(false), { passive: true });
wake(true);

window.addEventListener("pagehide", () => {
  clearInterval(fpsTimer);
  clearTimeout(idleTimer);
  view.stop();
});
