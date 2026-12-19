const test = require("node:test");
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const vm = require("node:vm");

const app = readFileSync(join(__dirname, "../ui/app.js"), "utf8");
function section(first, after) {
  const begin = app.indexOf(first);
  const end = app.indexOf(after, begin);
  assert(begin >= 0 && end > begin, `Не найден обработчик ${first}`);
  return app.slice(begin, end);
}

test("поздний ответ просмотра очищает подписку после выхода и сохраняет повторно открытый экран", async () => {
  const opens = [], stopped = [], shown = [];
  const context = vm.createContext({
    call: { me: { id: 1 } }, clearTimeout, console, $: () => ({}),
    showOverlay: () => {}, createScreenView: ({ peer }) => { shown.push(peer); return { stop() {} }; },
    invoke: (name, { id }) => {
      if (name === "open_viewer") return new Promise((resolve) => opens.push(resolve));
      assert.equal(name, "stop_watching");
      stopped.push(id);
      return Promise.resolve();
    },
  });
  vm.runInContext(section("const sv = {", "function showOverlay") +
    section("function closeScreenView()", "function setLandscape"), context);
  const peer = { id: 2, name: "Друг" };
  const leaving = context.openScreenView(peer);
  context.closeScreenView();
  context.call.me = null;
  opens.shift()();
  await leaving;
  assert.deepEqual(stopped, [2]);
  assert.deepEqual(shown, []);

  // Второй запрос завершается раньше первого. Его подписка должна пережить поздний ответ.
  context.call.me = { id: 3 };
  const older = context.openScreenView(peer);
  const newer = context.openScreenView(peer);
  opens.pop()();
  await newer;
  opens.shift()();
  await older;
  assert.deepEqual(stopped, [2]);
  assert.deepEqual(shown, [2]);
  assert.equal(vm.runInContext("sv.peer", context), 2);
});

test("ошибка интерфейса после connect освобождает звонок гостя и сервер хозяина", async () => {
  const handlers = section("async function joinTarget(", "// Вход по адресу") +
    section("async function openRoom(room)", "// -------");
  for (const hosting of [false, true]) {
    const events = [];
    const context = vm.createContext({
      join: { errors: new Map() }, roomsBusy: false, roomStarting: null, call: {},
      avatars: new Map(), checkName: () => true, $: () => ({}), renderJoin() {}, renderRooms() {},
      formValues: () => ({ name: "Тест" }), savedPasswords: () => ({}), recentRooms: () => [],
      prepareAudio() {}, rememberRecent() {}, forgetStatus() {}, needsPassword: () => false,
      errorText: (e) => e.message, notifiedMuted: false,
      invoke: async (name) => {
        events.push(name);
        if (name === "start_server") return { localAddress: "localhost", info: {}, room: { id: 1 } };
        if (name === "connect") return { me: { id: 1 } };
      },
      enterRoom: (_server, _name, joined) => {
        assert.equal(joined.me.id, 1);
        events.push("enterRoom");
        throw new Error("Ошибка окна");
      },
      leaveRoom: () => events.push("leaveRoom"),
    });
    vm.runInContext(handlers, context);
    if (hosting) await context.openRoom({ id: 1 });
    else await context.joinTarget({ key: "lan", kind: "lan", server: "localhost" });
    assert.deepEqual(events, hosting
      ? ["start_server", "connect", "enterRoom", "disconnect", "leaveRoom", "stop_server"]
      : ["connect", "enterRoom", "disconnect", "leaveRoom"]);
    assert.equal(context.join.errors.get(hosting ? "room:1" : "lan"), "Ошибка окна");
    assert(!context.roomsBusy && !context.join.busy);
  }
});

test("имена __proto__ и toString не ломают громкость и пароли", () => {
  const data = new Map();
  const context = vm.createContext({
    Object,
    Array,
    store: {
      get: (key, fallback) => (data.has(key) ? JSON.parse(data.get(key)) : fallback),
      set: (key, value) => data.set(key, JSON.stringify(value)),
    },
    invoke: async () => {},
  });
  const helpers = app.includes("function toNullDict(")
    ? section("function toNullDict(", "// -------")
    : "";
  vm.runInContext(
    helpers +
      section("function savedPasswords()", "function isInvite") +
      section("function savedVolumes()", 'listen("peer-joined"'),
    context,
  );

  data.set("volumes", JSON.stringify({}));
  data.set("roomPasswords", JSON.stringify({}));
  const initialVolumes = context.savedVolumes();
  const initialPasswords = context.savedPasswords();
  assert.equal(Object.getPrototypeOf(initialVolumes), null);
  assert.equal(Object.getPrototypeOf(initialPasswords), null);
  assert.equal(initialVolumes.toString, undefined);
  assert.equal(initialVolumes["__proto__"], undefined);
  assert.equal(initialPasswords.toString, undefined);
  assert.equal(initialPasswords["__proto__"], undefined);

  data.set("volumes", '{"__proto__":50,"toString":120}');
  data.set("roomPasswords", '{"__proto__":"s1","toString":"s2"}');
  const volumes = context.savedVolumes();
  const passwords = context.savedPasswords();
  assert.equal(volumes["__proto__"], 50);
  assert.equal(volumes.toString, 120);
  assert.equal(Object.prototype.polluted, undefined);
  assert.equal(Object.hasOwn(volumes, "__proto__"), true);
  assert.equal(Object.hasOwn(volumes, "toString"), true);
  assert.equal(passwords["__proto__"], "s1");
  assert.equal(passwords.toString, "s2");
  assert.equal(Object.hasOwn(passwords, "__proto__"), true);

  context.rememberPassword("__proto__", "s3");
  assert.equal(context.savedPasswords()["__proto__"], "s3");
  assert.equal(Object.getPrototypeOf(context.savedPasswords()), null);
  context.forgetPassword("__proto__");
  assert.equal(context.savedPasswords()["__proto__"], undefined);
});

test("DirectCallHost.finish во время start и call-reconnected не оставляет таймеры и восстанавливает поиск комнат", async () => {
  let resolveActivate;
  let resolveReconnect;
  let mode = "activate";
  const listeners = new Map();
  const events = [];
  const call = {
    mode: null, directChannelId: null, directChannelName: "", directVideo: false,
    hosting: null, hostRoom: null, me: null, peers: new Map(), quality: new Map(),
    statusTimer: null, qualityTimer: null, chat: [], chatPending: [],
    camera: false, cameraId: "", cameraViewers: 0, sharing: false, viewers: 0,
    reconnecting: false, server: "", title: "",
  };
  let lanStarts = 0;
  let timerStarts = 0;
  let cameraStarts = 0;
  const context = vm.createContext({
    window: {
      onDirectCallUpdate: (e) => events.push({ ...e }),
    },
    call,
    avatars: new Map(),
    qualityCounters: new Map(),
    cameraGeneration: 0,
    notifiedMuted: null,
    androidBridge: null,
    store: { get: (_k, d) => d },
    closeScreenView() {},
    clearCameraTiles() {},
    resetChatRender() {},
    closeMenus() {},
    applySavedVolume() {},
    setReconnecting(on) { call.reconnecting = on; },
    stopLanSearch() {},
    startLanSearch() { lanStarts++; },
    startCallTimers() { timerStarts++; },
    startCamera() { cameraStarts++; },
    clearInterval() {},
    toast: (msg) => events.push({ type: "toast", msg }),
    errorText: (e) => e.message,
    console,
    listen: (name, fn) => listeners.set(name, fn),
    invoke: (name) => {
      if (name === "activate_call") {
        return new Promise((resolve) => {
          if (mode === "activate") resolveActivate = resolve;
          else resolveReconnect = resolve;
        });
      }
      return Promise.resolve();
    },
  });
  vm.runInContext(
    section("let callSessionGen = 0;", "function leaveRoom(reason)"),
    context,
  );

  // 1) finish() во время await activate_call в DirectCallHost.start()
  const starting = context.window.DirectCallHost.start(
    { me: { id: 1, name: "Я" }, peers: [{ id: 2, name: "Друг" }], eventToken: 1 },
    { channelId: "ch1", channelName: "Друг", video: true, hosting: false },
  );
  context.window.DirectCallHost.finish();
  resolveActivate();
  await starting;
  assert.equal(timerStarts, 0);
  assert.equal(cameraStarts, 0);
  assert.equal(lanStarts, 1);
  assert.deepEqual(events, [{ type: "ended", reason: null, channelId: "ch1" }]);

  // 2) finish() во время await activate_call в call-reconnected
  events.length = 0;
  mode = "reconnect";
  call.mode = "direct";
  call.directChannelId = "ch2";
  call.me = { id: 1, name: "Я" };
  call.reconnecting = true;
  const reconnecting = listeners.get("call-reconnected")({
    payload: { me: { id: 1, name: "Я" }, peers: [{ id: 2, name: "Друг" }], eventToken: 2 },
  });
  context.window.DirectCallHost.finish();
  resolveReconnect();
  await reconnecting;
  assert.equal(lanStarts, 2);
  assert.deepEqual(events, [{ type: "ended", reason: null, channelId: "ch2" }]);

  // 3) onRoomsTabSelected перезапускает остановленные таймеры LAN/проверки комнат
  let tabStarts = 0;
  const tabContext = vm.createContext({
    window: {},
    lanTimer: null,
    roomCheckTimer: 1,
    roomsPanelVisible: () => true,
    startLanSearch() { tabStarts++; },
    refreshLan() { throw new Error("unexpected refreshLan"); },
    checkRecent() { throw new Error("unexpected checkRecent"); },
  });
  vm.runInContext(
    section("window.onRoomsTabSelected = () => {", "document.querySelector('#home-tabs"),
    tabContext,
  );
  tabContext.window.onRoomsTabSelected();
  assert.equal(tabStarts, 1);
});

test("peerMenu синхронизирует ползунок громкости при заглушении и переименовании, не мешая перетаскиванию", () => {
  const volumes = Object.assign(Object.create(null), { "Анна": 150 });
  const makeEl = (tag) => {
    const el = {
      tag,
      className: "",
      textContent: "",
      value: "",
      hidden: false,
      children: [],
      attributes: new Map(),
      classList: { toggle() {}, add() {}, remove() {}, contains: () => false },
      append(...nodes) { this.children.push(...nodes); },
      replaceChildren(...nodes) { this.children = nodes; },
      addEventListener() {},
      setAttribute(k, v) { this.attributes.set(k, v); },
      removeAttribute(k) { this.attributes.delete(k); },
      closest: () => null,
      querySelector: () => null,
    };
    return el;
  };
  const doc = {
    activeElement: null,
    createElement: makeEl,
    createTextNode: (text) => ({ textContent: text }),
  };
  const context = vm.createContext({
    Object,
    Array,
    document: doc,
    call: { me: { id: 1, admin: false }, quality: new Map() },
    store: { get: (k, d) => (k === "volumes" ? volumes : d), set() {} },
    icon: () => makeEl("svg"),
    toggleButton: (_id, _icon) => makeEl("button"),
    closeMenus() {},
    setLocalMute() {},
    invoke: async () => {},
  });
  vm.runInContext(
    section("function toNullDict(", "// -------") +
      section("function peerMenu(", "function qualityLine(") +
      section("function volumeControl(", 'listen("peer-joined"'),
    context,
  );

  let peer = { id: 2, name: "Друг", serverMuted: false };
  const ctrl = context.peerMenu(() => peer);
  const menu = ctrl.wrap.children[1];
  const volumeRow = menu.children[1];
  const slider = volumeRow.children[1];
  const output = volumeRow.children[2];
  assert.equal(slider.value, "100");
  assert.equal(output.textContent, "100%");

  // Заглушение обновляет ползунок и подпись процентов.
  volumes["Друг"] = 0;
  ctrl.update(peer);
  assert.equal(slider.value, "0");
  assert.equal(output.textContent, "0%");

  // Во время перетаскивания (slider в фокусе) обновление не сбивает значение.
  slider.value = "75";
  output.textContent = "75%";
  doc.activeElement = slider;
  volumes["Друг"] = 20;
  ctrl.update(peer);
  assert.equal(slider.value, "75");
  assert.equal(output.textContent, "75%");

  // После снятия фокуса и переименования собеседника ползунок подтягивает его сохранённую громкость.
  doc.activeElement = null;
  peer = { id: 2, name: "Анна", serverMuted: false };
  ctrl.update(peer);
  assert.equal(slider.value, "150");
  assert.equal(output.textContent, "150%");
});

test("устаревший call-ended не останавливает новый сервер и не завершает новый звонок", async () => {
  const listeners = new Map();
  const invoked = [];
  const ended = [];
  let resolveDisconnect;
  let resolveStopServer;
  let onStopServerStarted;
  let disconnectMode = "deferred";
  let stopServerMode = "deferred";

  const call = {
    mode: "direct",
    directChannelId: "ch-1",
    directChannelName: "Мама",
    directVideo: false,
    hosting: { name: "Мама", direct: true },
    hostRoom: null,
    me: { id: 1, name: "Иван" },
    peers: new Map(),
    quality: new Map(),
    statusTimer: null,
    qualityTimer: null,
    chat: [],
    chatPending: [],
    camera: false,
    cameraId: "",
    cameraViewers: 0,
    sharing: false,
    viewers: 0,
    reconnecting: false,
    server: "127.0.0.1",
    title: "Мама",
  };

  const context = vm.createContext({
    window: {
      onDirectCallUpdate: (e) => ended.push({ ...e }),
    },
    call,
    avatars: new Map(),
    qualityCounters: new Map(),
    cameraGeneration: 0,
    notifiedMuted: null,
    androidBridge: null,
    store: { get: (_k, d) => d },
    closeScreenView() {},
    clearCameraTiles() {},
    resetChatRender() {},
    closeMenus() {},
    applySavedVolume() {},
    setReconnecting(on) {
      call.reconnecting = on;
    },
    stopLanSearch() {},
    startLanSearch() {},
    startCallTimers() {},
    startCamera() {},
    clearInterval() {},
    toast() {},
    errorText: (e) => e.message,
    leaveRoom: (reason) => ended.push({ type: "leaveRoom", reason }),
    console,
    listen: (name, fn) => listeners.set(name, fn),
    invoke: (name) => {
      invoked.push(name);
      if (name === "disconnect" && disconnectMode === "deferred") {
        return new Promise((resolve) => {
          resolveDisconnect = resolve;
        });
      }
      if (name === "stop_server" && stopServerMode === "deferred") {
        onStopServerStarted?.();
        return new Promise((resolve) => {
          resolveStopServer = resolve;
        });
      }
      return Promise.resolve();
    },
  });

  vm.runInContext(
    section("let callSessionGen = 0;", "function leaveRoom(reason)") +
      section('listen("call-ended",', "// Вкладки и чат"),
    context,
  );

  // Случай 1: во время await disconnect стартует новый звонок — stop_server и finishDirectCall не вызываются.
  const stale1 = listeners.get("call-ended")({ payload: { reason: "старый" } });
  const newStart1 = context.window.DirectCallHost.start(
    { me: { id: 10, name: "Иван" }, peers: [{ id: 20, name: "Брат" }], eventToken: 2 },
    { channelId: "ch-2", channelName: "Брат", video: false, hosting: true },
  );
  await newStart1;
  resolveDisconnect();
  await stale1;

  assert.deepEqual(invoked, ["disconnect", "activate_call"]);
  assert.equal(context.window.DirectCallHost.isActive(), true);
  assert.equal(call.directChannelId, "ch-2");
  assert.deepEqual({ ...call.hosting }, { name: "Брат", direct: true });
  assert.deepEqual(ended, []);

  // Случай 2: во время await stop_server стартует новый звонок — finishDirectCall не вызывается.
  invoked.length = 0;
  disconnectMode = "immediate";
  stopServerMode = "deferred";
  const stopServerEntered = new Promise((resolve) => {
    onStopServerStarted = resolve;
  });
  const stale2 = listeners.get("call-ended")({ payload: { reason: "старый-2" } });
  await stopServerEntered;
  const newStart2 = context.window.DirectCallHost.start(
    { me: { id: 30, name: "Иван" }, peers: [{ id: 40, name: "Сестра" }], eventToken: 3 },
    { channelId: "ch-3", channelName: "Сестра", video: false, hosting: true },
  );
  await newStart2;
  resolveStopServer();
  await stale2;

  assert.deepEqual(invoked, ["disconnect", "stop_server", "activate_call"]);
  assert.equal(context.window.DirectCallHost.isActive(), true);
  assert.equal(call.directChannelId, "ch-3");
  assert.deepEqual(ended, []);

  // Случай 3: актуальный call-ended без смены callSessionGen завершает звонок как обычно.
  invoked.length = 0;
  stopServerMode = "immediate";
  await listeners.get("call-ended")({ payload: { reason: "сброс" } });
  assert.deepEqual(invoked, ["disconnect", "stop_server"]);
  assert.equal(context.window.DirectCallHost.isActive(), false);
  assert.deepEqual(ended, [
    { type: "ended", reason: "Звонок завершён: сброс", channelId: "ch-3" },
  ]);
});
