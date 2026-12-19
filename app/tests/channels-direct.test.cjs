const test = require("node:test");
const assert = require("node:assert/strict");
const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const vm = require("node:vm");

const channelsCode = readFileSync(join(__dirname, "../ui/channels.js"), "utf8");

function makeClassList() {
  const set = new Set();
  return {
    add(...names) {
      for (const n of names) if (n) set.add(n);
    },
    remove(...names) {
      for (const n of names) set.delete(n);
    },
    toggle(name, force) {
      if (force === undefined) {
        if (set.has(name)) {
          set.delete(name);
          return false;
        }
        set.add(name);
        return true;
      }
      if (force) set.add(name);
      else set.delete(name);
      return Boolean(force);
    },
    contains(name) {
      return set.has(name);
    },
    toArray() {
      return [...set];
    },
  };
}

function makeChildrenCollection(items) {
  return new Proxy(
    {},
    {
      get(_target, prop) {
        if (prop === "length") return items.length;
        if (prop === Symbol.iterator) return () => items[Symbol.iterator]();
        if (prop === "item") return (i) => items[i] ?? null;
        if (typeof prop === "string" && /^\d+$/.test(prop)) return items[Number(prop)];
        return undefined;
      },
    },
  );
}

function makeEl(tag = "div", id = "") {
  const listeners = new Map();
  let _innerHTML = "";
  const childItems = [];
  const children = makeChildrenCollection(childItems);
  const el = {
    tagName: tag.toUpperCase(),
    id,
    className: "",
    textContent: "",
    value: "",
    checked: false,
    disabled: false,
    hidden: false,
    title: "",
    scrollTop: 0,
    scrollHeight: 100,
    clientHeight: 100,
    dataset: {},
    style: {
      setProperty(k, v) {
        this[k] = v;
      },
    },
    attributes: new Map(),
    get children() {
      return children;
    },
    parentElement: null,
    classList: makeClassList(),
    get innerHTML() {
      return _innerHTML;
    },
    set innerHTML(val) {
      _innerHTML = String(val);
      if (_innerHTML === "") childItems.length = 0;
    },
    append(...nodes) {
      for (const node of nodes) {
        if (node && typeof node === "object") node.parentElement = this;
        childItems.push(node);
      }
    },
    prepend(...nodes) {
      for (const node of nodes) {
        if (node && typeof node === "object") node.parentElement = this;
      }
      childItems.unshift(...nodes);
    },
    replaceChildren(...nodes) {
      childItems.length = 0;
      this.append(...nodes);
    },
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    removeEventListener(type, fn) {
      const list = listeners.get(type);
      if (!list) return;
      const idx = list.indexOf(fn);
      if (idx >= 0) list.splice(idx, 1);
    },
    dispatchEvent(evt) {
      const list = listeners.get(evt.type) || [];
      for (const fn of [...list]) fn.call(this, evt);
    },
    click() {
      this.dispatchEvent({ type: "click", target: this, preventDefault() {}, stopPropagation() {} });
    },
    setAttribute(k, v) {
      this.attributes.set(k, String(v));
      if (k.startsWith("data-")) {
        const camel = k.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase());
        this.dataset[camel] = String(v);
      }
    },
    getAttribute(k) {
      return this.attributes.has(k) ? this.attributes.get(k) : null;
    },
    removeAttribute(k) {
      this.attributes.delete(k);
    },
    closest() {
      return null;
    },
    querySelector(sel) {
      return this.querySelectorAll(sel)[0] || null;
    },
    querySelectorAll(sel) {
      const matches = [];
      const walk = (node) => {
        if (!node || typeof node !== "object" || !node.children) return;
        for (const child of node.children) {
          if (child && typeof child === "object") {
            if (sel.startsWith(".") && child.className?.split(/\s+/).includes(sel.slice(1))) {
              matches.push(child);
            } else if (sel.startsWith("#") && child.id === sel.slice(1)) {
              matches.push(child);
            }
            walk(child);
          }
        }
      };
      walk(this);
      return matches;
    },
    focus() {},
    requestSubmit() {
      this.dispatchEvent({ type: "submit", target: this, preventDefault() {}, stopPropagation() {} });
    },
  };
  return el;
}

function createHarness(options = {}) {
  const elements = new Map();
  const getEl = (id) => {
    if (!elements.has(id)) {
      const el = makeEl("div", id);
      if (
        id === "channel-view" ||
        id === "ch-call-stage" ||
        id === "ch-call-bar" ||
        id === "ch-call-self-pip" ||
        id === "ch-call-self-canvas" ||
        id === "ch-call-remote-canvas" ||
        id === "ch-call-opts-menu" ||
        id === "ch-waiting-banner" ||
        id === "home-active-call-bar" ||
        id === "incoming-call-overlay" ||
        id === "gaming-call-banner" ||
        id === "qr-sheet" ||
        id === "wizard-sheet" ||
        id === "ch-active-call" ||
        id === "ch-call-unread" ||
        id === "ch-call-chat-unread"
      ) {
        el.hidden = true;
      }
      elements.set(id, el);
    }
    return elements.get(id);
  };

  const homeTabChats = makeEl("button");
  homeTabChats.dataset.homeTab = "chats";
  const homeTabRooms = makeEl("button");
  homeTabRooms.dataset.homeTab = "rooms";
  const qrTabCreate = makeEl("button");
  qrTabCreate.dataset.qrTab = "create";
  const qrTabJoin = makeEl("button");
  qrTabJoin.dataset.qrTab = "join";
  const qrTabDevice = makeEl("button");
  qrTabDevice.dataset.qrTab = "device";

  const docListeners = new Map();
  const doc = {
    hidden: false,
    activeElement: null,
    documentElement: makeEl("html"),
    getElementById: getEl,
    createElement: (tag) => makeEl(tag),
    createTextNode: (text) => ({ nodeType: 3, textContent: String(text) }),
    importNode: (node) => node,
    querySelectorAll(sel) {
      if (sel === "#home-tabs button") return [homeTabChats, homeTabRooms];
      if (sel === "#qr-mode-tabs button") return [qrTabCreate, qrTabJoin, qrTabDevice];
      return [];
    },
    querySelector(sel) {
      return this.querySelectorAll(sel)[0] || null;
    },
    addEventListener(type, fn) {
      if (!docListeners.has(type)) docListeners.set(type, []);
      docListeners.get(type).push(fn);
    },
    dispatchEvent(evt) {
      for (const fn of docListeners.get(evt.type) || []) fn(evt);
    },
  };

  const listeners = new Map();
  const invokeLog = [];
  const viewLog = [];
  const enterRoomCalls = [];
  const directStartCalls = [];
  const directFinishCalls = [];
  const screenViews = [];
  const toasts = [];
  const presenceSyncs = [];
  const storeData = new Map(Object.entries(options.store || {}));
  let iconCounter = 0;

  const win = {
    document: doc,
    DirectCallHost: {
      async start(joined, opts) {
        directStartCalls.push({ joined, opts });
        if (options.onDirectStart) await options.onDirectStart(joined, opts, directStartCalls.length);
        context.call.mode = "direct";
        context.call.me = joined.me;
        context.call.directChannelId = opts.channelId;
        context.call.directChannelName = opts.channelName;
        context.call.directVideo = Boolean(opts.video);
        context.call.hosting = opts.hosting ? { name: opts.channelName, direct: true } : null;
        context.call.peers = new Map((joined.peers || []).map((p) => [p.id, p]));
        if (opts.video) {
          context.call.camera = true;
          context.call.cameraId = "front";
          win.onDirectCallUpdate?.({
            type: "camera-changed",
            camera: true,
            cameraId: "front",
            cameraViewers: 0,
          });
        }
      },
      finish(reason = null) {
        directFinishCalls.push(reason);
        const wasDirect = context.call.mode === "direct";
        const chId = context.call.directChannelId;
        context.call.mode = null;
        context.call.me = null;
        context.call.camera = false;
        context.call.hosting = null;
        context.call.directChannelId = null;
        context.call.peers.clear();
        if (wasDirect) {
          win.onDirectCallUpdate?.({ type: "ended", reason, channelId: chId });
        }
      },
      toggleMic() {},
      toggleDeafen() {},
      toggleCamera() {},
      flipCamera() {},
      setPeerVolume() {},
      getPeer() {
        return context.call.peers.values().next().value ?? null;
      },
      isActive() {
        return context.call.mode === "direct" && Boolean(context.call.me);
      },
    },
  };

  const context = vm.createContext({
    $: getEl,
    window: win,
    document: doc,
    navigator: { clipboard: { writeText: async () => {} } },
    CSS: { escape: (s) => String(s) },
    DOMParser: class {
      parseFromString() {
        return { documentElement: makeEl("svg") };
      }
    },
    Intl,
    Map,
    Set,
    Date,
    Object,
    Array,
    Math,
    JSON,
    Number,
    String,
    Boolean,
    Promise,
    console,
    setTimeout: (fn) => {
      return { fn, unref() {} };
    },
    clearTimeout() {},
    setInterval: (fn) => {
      return { fn, unref() {} };
    },
    clearInterval() {},
    isAndroid: Boolean(options.isAndroid),
    currentMode: options.currentMode || "voice",
    androidBridge: {
      syncPresence: (cfg, enabled) => presenceSyncs.push({ cfg, enabled }),
      prepareCall: () => {},
      callStarted: () => {},
      callEnded: () => {},
      dismissIncomingCall: () => {},
      networkType: () => "wifi",
      ...(options.androidBridge || {}),
    },
    call: {
      mode: null,
      me: null,
      hosting: null,
      camera: false,
      cameraId: "",
      directChannelId: null,
      peers: new Map(),
    },
    store: {
      get: (k, d) => (storeData.has(k) ? storeData.get(k) : d),
      set: (k, v) => storeData.set(k, v),
    },
    icon: (name, crossed = false) => {
      const svg = makeEl("svg");
      svg.dataset.iconName = String(name);
      svg.dataset.crossed = String(Boolean(crossed));
      svg.dataset.seq = String(++iconCounter);
      return svg;
    },
    paintAvatar: (el, name) => {
      el.textContent = (name || "?")[0];
    },
    toast: (msg) => toasts.push(msg),
    errorText: (e) => (e && e.message ? e.message : String(e)),
    showView: (name) => {
      viewLog.push(name);
      getEl("connect-view").hidden = name !== "connect";
      getEl("room-view").hidden = name !== "room";
      getEl("channel-view").hidden = name !== "channel";
    },
    enterRoom: async (...args) => {
      enterRoomCalls.push(args);
    },
    leaveRoom: () => {},
    prepareAudio: async () => {},
    stopMicTest: async () => {},
    audioRoute: () => "auto",
    setAudioRoute: () => {},
    formValues: () => ({ name: "Иван", input: "", output: "" }),
    renderWho: () => {},
    closeSettings: () => {},
    chooseDevice: async () => {},
    startCamera: () => {},
    createScreenView: (cfg) => {
      const sv = {
        cfg,
        stopped: false,
        stop() {
          this.stopped = true;
        },
        setLayer(layer) {
          cfg.camera.layer = layer;
        },
      };
      screenViews.push(sv);
      return sv;
    },
    listen: (name, fn) => {
      listeners.set(name, fn);
      return Promise.resolve(() => listeners.delete(name));
    },
    invoke: async (cmd, args = {}) => {
      invokeLog.push({ cmd, args });
      if (options.onInvoke) {
        return options.onInvoke(cmd, args, invokeLog);
      }
      if (cmd === "get_profile") {
        return {
          userId: "u-ivan",
          deviceId: "d-pc",
          name: "Иван",
          simpleMode: false,
          backgroundEnabled: true,
          deviceLabel: "с ПК",
        };
      }
      if (cmd === "list_channels") {
        return options.channels || [
          { id: "ch-a", name: "Мама", unread: 0, lastText: "Привет", lastTimeMs: 1000, activeCall: null },
          { id: "ch-b", name: "Брат", unread: 0, lastText: "Здорово", lastTimeMs: 2000, activeCall: null },
        ];
      }
      if (cmd === "get_channel_messages") return options.messages?.[args.channelId] || [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        return {
          callId: args.channelId === "ch-a" ? 101 : 202,
          channelId: args.channelId,
          channelName: args.channelId === "ch-a" ? "Мама" : "Брат",
          video: Boolean(args.video),
          hosting: true,
          joined: {
            me: { id: 1, name: "Иван", muted: false, deafened: false, camera: Boolean(args.video) },
            peers: [{ id: 2, name: "Мама", muted: false, deafened: false, camera: true }],
            eventToken: 1,
          },
        };
      }
      if (cmd === "answer_channel_call") {
        return {
          callId: args.callId,
          channelId: args.channelId,
          channelName: args.channelId === "ch-a" ? "Мама" : "Брат",
          video: Boolean(args.video),
          hosting: false,
          joined: {
            me: { id: 1, name: "Иван", muted: false, deafened: false, camera: Boolean(args.video) },
            peers: [{ id: 2, name: "Мама", muted: false, deafened: false, camera: Boolean(args.video) }],
            eventToken: 2,
          },
        };
      }
      return undefined;
    },
  });

  vm.runInContext(channelsCode, context);

  return {
    context,
    win,
    doc,
    getEl,
    listeners,
    invokeLog,
    viewLog,
    enterRoomCalls,
    directStartCalls,
    directFinishCalls,
    screenViews,
    toasts,
    presenceSyncs,
    flush: async () => {
      for (let i = 0; i < 30; i++) await Promise.resolve();
    },
    emit: async (name, payload) => {
      const fn = listeners.get(name);
      assert(fn, `Не зарегистрирован слушатель ${name}`);
      await fn({ payload });
    },
  };
}

test("звонок 1-на-1 запускается внутри чата без перехода в room-view", async () => {
  const h = createHarness();
  await h.flush();

  // Открываем чат ch-a и запускаем видеозвонок.
  const firstCard = h.getEl("channel-list").children[0];
  assert(firstCard, "ожидалась карточка чата");
  firstCard.children[0].click();
  await h.flush();

  h.getEl("ch-video-btn").click();
  await h.flush();

  assert.equal(h.directStartCalls.length, 1, "должен вызываться DirectCallHost.start");
  assert.equal(h.enterRoomCalls.length, 0, "enterRoom не должен вызываться для 1-на-1 звонка");
  assert(!h.viewLog.includes("room"), "не должно быть перехода в room-view");
  assert.equal(h.getEl("ch-call-stage").hidden, false, "#ch-call-stage должен быть показан");
  assert.equal(h.getEl("channel-view").hidden, false, "пользователь остаётся в #channel-view");

  const remoteSub = h.screenViews.find((v) => v.cfg.peer === 2);
  assert(remoteSub, "должна создаться подписка createScreenView на видео собеседника");
  assert.equal(remoteSub.cfg.camera.layer, 2, "видео собеседника должно запрашиваться на layer: 2");
});

test("переключение звонка дожидается завершения предыдущего end_channel_call", async () => {
  const order = [];
  let releaseEndA;
  const endAPromise = new Promise((resolve) => {
    releaseEndA = resolve;
  });
  const h = createHarness({
    onInvoke: async (cmd, args) => {
      if (cmd === "get_profile") {
        return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        return [
          { id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null },
          { id: "ch-b", name: "Брат", unread: 0, lastText: null, lastTimeMs: null, activeCall: null },
        ];
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        order.push(`start:${args.channelId}`);
        return {
          callId: args.channelId === "ch-a" ? 111 : 222,
          channelId: args.channelId,
          channelName: args.channelId === "ch-a" ? "Мама" : "Брат",
          video: Boolean(args.video),
          hosting: true,
          joined: { me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: 1 },
        };
      }
      if (cmd === "end_channel_call") {
        order.push(`end-begin:${args.channelId}`);
        if (args.channelId === "ch-a") await endAPromise;
        order.push(`end-done:${args.channelId}`);
        return undefined;
      }
      return undefined;
    },
  });
  await h.flush();

  // Стартуем звонок A.
  h.getEl("channel-list").children[0].children[0].click();
  await h.flush();
  h.getEl("ch-audio-btn").click();
  await h.flush();
  assert.deepEqual(order, ["start:ch-a"]);

  // Возвращаемся в список, открываем B и звоним B пока end_channel_call для A висит.
  h.getEl("ch-back-btn").click();
  await h.flush();
  h.getEl("channel-list").children[1].children[0].click();
  await h.flush();
  h.getEl("ch-audio-btn").click();
  await h.flush();

  assert.deepEqual(order, ["start:ch-a", "end-begin:ch-a"], "start B не должен запускаться до завершения end A");

  releaseEndA();
  await h.flush();
  assert.deepEqual(order, ["start:ch-a", "end-begin:ch-a", "end-done:ch-a", "start:ch-b"]);
});

test("channel-call-host-switch безопасно завершает звонок при отмене или ошибке", async () => {
  // Случай 1: отмена (hangup) во время switch_channel_call_host.
  let resolveSwitch;
  let disconnectCount = 0;
  const h1 = createHarness({
    onInvoke: async (cmd, args) => {
      if (cmd === "get_profile") {
        return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        return [{ id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null }];
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        return {
          callId: 301,
          channelId: "ch-a",
          channelName: "Мама",
          video: false,
          hosting: true,
          joined: { me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: 1 },
        };
      }
      if (cmd === "switch_channel_call_host") {
        return new Promise((resolve) => {
          resolveSwitch = resolve;
        });
      }
      if (cmd === "disconnect") {
        disconnectCount++;
        return undefined;
      }
      return undefined;
    },
  });
  await h1.flush();
  h1.getEl("channel-list").children[0].children[0].click();
  await h1.flush();
  h1.getEl("ch-audio-btn").click();
  await h1.flush();

  const switching = h1.emit("channel-call-host-switch", {
    channelId: "ch-a",
    callId: 301,
    hostInvite: "poi-new",
  });
  h1.getEl("ch-call-end-btn").click();
  await h1.flush();
  resolveSwitch({ me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: 2 });
  await switching;
  await h1.flush();
  assert.equal(disconnectCount, 1, "при отмене во время переключения хоста должен вызваться disconnect без TypeError");
  assert.equal(h1.getEl("ch-call-stage").hidden, true);

  // Случай 2: ошибка switch_channel_call_host закрывает сцену звонка.
  const h2 = createHarness({
    onInvoke: async (cmd) => {
      if (cmd === "get_profile") {
        return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        return [{ id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null }];
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        return {
          callId: 302,
          channelId: "ch-a",
          channelName: "Мама",
          video: true,
          hosting: true,
          joined: { me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: 1 },
        };
      }
      if (cmd === "switch_channel_call_host") {
        throw new Error("хост недоступен");
      }
      return undefined;
    },
  });
  await h2.flush();
  h2.getEl("channel-list").children[0].children[0].click();
  await h2.flush();
  h2.getEl("ch-video-btn").click();
  await h2.flush();
  assert.equal(h2.getEl("ch-call-stage").hidden, false);

  await h2.emit("channel-call-host-switch", {
    channelId: "ch-a",
    callId: 302,
    hostInvite: "poi-bad",
  });
  await h2.flush();
  assert.equal(h2.getEl("ch-call-stage").hidden, true, "ошибка переключения хоста должна закрыть сцену звонка");
  assert.equal(h2.win.DirectCallHost.isActive(), false);
  assert(h2.toasts.some((t) => t.includes("хост недоступен")));
});

test("glare-join автоматически переключается на входящий оффер без зависания", async () => {
  const h = createHarness();
  await h.flush();

  h.getEl("channel-list").children[0].children[0].click();
  await h.flush();
  h.getEl("ch-audio-btn").click();
  await h.flush();

  await h.emit("channel-call-glare-join", {
    callId: 777,
    channelId: "ch-a",
    channelName: "Мама",
    video: true,
    hostInvite: "poi-mom",
    callerId: "u-aaa",
    callerName: "Мама",
    symmetricNat: false,
    onWifi: true,
    startedMs: 1000,
    answered: false,
  });
  await h.flush();

  const answered = h.invokeLog.find((c) => c.cmd === "answer_channel_call");
  assert(answered, "glare-join должен вызвать answer_channel_call");
  assert.equal(answered.args.channelId, "ch-a");
  assert.equal(answered.args.callId, 777);
  assert.equal(h.getEl("ch-call-stage").hidden, false);
  assert.equal(
    h.invokeLog.some((c) => c.cmd === "end_channel_call" && c.args.callId === 777),
    false,
    "нельзя отправлять end_channel_call для нового входящего оффера glare",
  );
});

test("повторное сообщение и channel-ack не дергают syncAndroidPresence и патчат галочки точечно", async () => {
  const initialMsgs = [
    {
      id: 1,
      channelId: "ch-a",
      senderId: "u-ivan",
      deviceId: "d-pc",
      senderName: "Иван",
      deviceLabel: "с ПК",
      timeMs: 1000,
      text: "Первое",
      status: "sent",
    },
    {
      id: 2,
      channelId: "ch-a",
      senderId: "u-ivan",
      deviceId: "d-pc",
      senderName: "Иван",
      deviceLabel: "с ПК",
      timeMs: 2000,
      text: "Второе",
      status: "sent",
    },
  ];
  const h = createHarness({ messages: { "ch-a": initialMsgs } });
  await h.flush();

  const initialSyncs = h.presenceSyncs.length;
  assert.equal(initialSyncs, 1, "syncAndroidPresence вызывается один раз при инициализации");

  h.getEl("channel-list").children[0].children[0].click();
  await h.flush();

  const box = h.getEl("ch-messages");
  assert.equal(box.children.length, 2);
  const row1Before = box.children[0];
  const row2Before = box.children[1];

  // Приходит новое входящее сообщение — syncAndroidPresence не вызывается, старые строки сохраняются.
  await h.emit("channel-message", {
    id: 3,
    channelId: "ch-a",
    senderId: "u-mom",
    deviceId: "d-phone",
    senderName: "Мама",
    deviceLabel: "",
    timeMs: 3000,
    text: "Привет!",
    status: "delivered",
  });
  await h.flush();
  assert.equal(h.presenceSyncs.length, initialSyncs, "channel-message не должен дёргать syncAndroidPresence");
  assert.equal(box.children.length, 3);
  assert.equal(box.children[0], row1Before, "старые DOM-узлы не должны пересоздаваться");
  assert.equal(box.children[1], row2Before, "старые DOM-узлы не должны пересоздаваться");

  // Повторное сообщение с тем же id=3 не дублируется и не пересоздаёт DOM.
  await h.emit("channel-message", {
    id: 3,
    channelId: "ch-a",
    senderId: "u-mom",
    deviceId: "d-phone",
    senderName: "Мама",
    deviceLabel: "",
    timeMs: 3000,
    text: "Привет!",
    status: "delivered",
  });
  await h.flush();
  assert.equal(h.presenceSyncs.length, initialSyncs, "повторный channel-message не должен дёргать syncAndroidPresence");
  assert.equal(box.children.length, 3, "дубликат сообщения не должен добавляться в ленту");
  assert.equal(box.children[0], row1Before);
  assert.equal(box.children[1], row2Before);

  const status1Before = row1Before.querySelector(".ch-msg-status");
  const status2Before = row2Before.querySelector(".ch-msg-status");
  assert(status1Before && status2Before, "у исходящих сообщений должен быть контейнер .ch-msg-status");
  const icon2SeqBefore = status2Before.children[0].dataset.seq;

  // Приходит ACK только для сообщения id=1.
  await h.emit("channel-ack", { channelId: "ch-a", ids: [1] });
  await h.flush();

  assert.equal(h.presenceSyncs.length, initialSyncs, "channel-ack не должен дёргать syncAndroidPresence");
  assert.equal(box.children[0], row1Before, "ACK не должен пересоздавать строку");
  assert.equal(status1Before.children[0].dataset.iconName, "checks", "у сообщения 1 должна стать двойная галочка");
  assert.equal(status2Before.children[0].dataset.iconName, "check", "у сообщения 2 должна остаться одна галочка");
  assert.equal(status2Before.children[0].dataset.seq, icon2SeqBefore, "иконка сообщения 2 не должна перерисовываться");
});

test("glare-join во время медленного start_channel_call не вызывает end_channel_call поверх нового звонка", async () => {
  let resolveSlowStart;
  const endCalls = [];
  const h = createHarness({
    onInvoke: async (cmd, args) => {
      if (cmd === "get_profile") {
        return { userId: "u-bbb", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        return [{ id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null }];
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        return new Promise((resolve) => {
          resolveSlowStart = resolve;
        });
      }
      if (cmd === "answer_channel_call") {
        return {
          callId: args.callId,
          channelId: args.channelId,
          channelName: "Мама",
          video: Boolean(args.video),
          hosting: false,
          joined: {
            me: { id: 1, name: "Иван", muted: false, deafened: false, camera: Boolean(args.video) },
            peers: [{ id: 2, name: "Мама", muted: false, deafened: false, camera: Boolean(args.video) }],
            eventToken: 2,
          },
        };
      }
      if (cmd === "end_channel_call") {
        endCalls.push(args);
        return undefined;
      }
      return undefined;
    },
  });
  await h.flush();

  h.getEl("channel-list").children[0].children[0].click();
  await h.flush();

  // Начинаем медленный исходящий вызов.
  h.getEl("ch-audio-btn").click();
  await h.flush();
  assert.equal(typeof resolveSlowStart, "function");

  // Пока start_channel_call ещё висит, приходит glare-join и полностью завершается (включая finally).
  await h.emit("channel-call-glare-join", {
    callId: 888,
    channelId: "ch-a",
    channelName: "Мама",
    video: true,
    hostInvite: "poi-mom",
    callerId: "u-aaa",
    callerName: "Мама",
    symmetricNat: false,
    onWifi: true,
    startedMs: 1000,
    answered: false,
  });
  await h.flush();
  assert.equal(h.win.DirectCallHost.isActive(), true);
  assert.equal(h.getEl("ch-call-stage").hidden, false);

  // Теперь медленный start_channel_call наконец завершается — он НЕ должен звать end_channel_call.
  resolveSlowStart({
    callId: 555,
    channelId: "ch-a",
    channelName: "Мама",
    video: false,
    hosting: true,
    joined: { me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: 1 },
  });
  await h.flush();

  assert.deepEqual(endCalls, [], "поздний start_channel_call не должен вызывать end_channel_call поверх glare-звонка");
  assert.equal(h.win.DirectCallHost.isActive(), true);
  assert.equal(h.getEl("ch-call-stage").hidden, false);
});

test("ошибка DirectCallHost.start и channel-call-ended во время запуска освобождают callBusy и показывают ошибку", async () => {
  // Случай A: DirectCallHost.start падает с ошибкой — должен показаться toast и callBusy должен сброситься.
  let startAttempt = 0;
  const h1 = createHarness({
    onDirectStart: async (_joined, _opts, n) => {
      if (n === 1) throw new Error("сбой аудиоустройства");
    },
    onInvoke: async (cmd, args) => {
      if (cmd === "get_profile") {
        return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        return [{ id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null }];
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        startAttempt++;
        return {
          callId: 900 + startAttempt,
          channelId: args.channelId,
          channelName: "Мама",
          video: Boolean(args.video),
          hosting: true,
          joined: { me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: startAttempt },
        };
      }
      return undefined;
    },
  });
  await h1.flush();

  h1.getEl("channel-list").children[0].children[0].click();
  await h1.flush();

  h1.getEl("ch-audio-btn").click();
  await h1.flush();
  assert.equal(h1.getEl("ch-call-stage").hidden, true, "при ошибке DirectCallHost.start сцена должна закрыться");
  assert(h1.toasts.some((t) => t.includes("сбой аудиоустройства")), "должен показаться русский toast с ошибкой");

  // Следующий звонок обязан запуститься (callBusy не залип).
  h1.getEl("ch-video-btn").click();
  await h1.flush();
  assert.equal(startAttempt, 2, "после ошибки DirectCallHost.start callBusy должен освободиться");
  assert.equal(h1.getEl("ch-call-stage").hidden, false);

  // Случай B: channel-call-ended приходит во время DirectCallHost.start (переход прерван) — callBusy освобождается.
  let resolveSecondDirect;
  let callsB = 0;
  const h2 = createHarness({
    onDirectStart: async (_joined, _opts, n) => {
      if (n === 1) {
        return new Promise((resolve) => {
          resolveSecondDirect = resolve;
        });
      }
    },
    onInvoke: async (cmd, args) => {
      if (cmd === "get_profile") {
        return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        return [{ id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null }];
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "start_channel_call") {
        callsB++;
        return {
          callId: 950 + callsB,
          channelId: args.channelId,
          channelName: "Мама",
          video: false,
          hosting: true,
          joined: { me: { id: 1, name: "Иван", muted: false, deafened: false }, peers: [], eventToken: callsB },
        };
      }
      return undefined;
    },
  });
  await h2.flush();

  h2.getEl("channel-list").children[0].children[0].click();
  await h2.flush();
  h2.getEl("ch-audio-btn").click();
  await h2.flush();
  assert.equal(typeof resolveSecondDirect, "function");

  await h2.emit("channel-call-ended", { channelId: "ch-a", callId: 951, reason: "отклонён" });
  resolveSecondDirect();
  await h2.flush();

  assert.equal(h2.getEl("ch-call-stage").hidden, true);
  h2.getEl("ch-audio-btn").click();
  await h2.flush();
  assert.equal(callsB, 2, "после channel-call-ended во время запуска следующий звонок должен стартовать");
  assert.equal(h2.getEl("ch-call-stage").hidden, false);
});

test("ответ на звонок в ещё не закэшированном чате сразу и после refreshChannels показывает #ch-call-stage", async () => {
  let listCalls = 0;
  let resolveSecondList;
  const h = createHarness({
    onInvoke: async (cmd, args) => {
      if (cmd === "get_profile") {
        return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
      }
      if (cmd === "list_channels") {
        listCalls++;
        if (listCalls === 1) return [];
        return new Promise((resolve) => {
          resolveSecondList = resolve;
        });
      }
      if (cmd === "get_channel_messages") return [];
      if (cmd === "channels_presence_config") return "{}";
      if (cmd === "answer_channel_call") {
        return {
          callId: args.callId,
          channelId: args.channelId,
          channelName: "Бабушка",
          video: Boolean(args.video),
          hosting: false,
          joined: {
            me: { id: 1, name: "Иван", muted: false, deafened: false, camera: Boolean(args.video) },
            peers: [{ id: 2, name: "Бабушка", muted: false, deafened: false, camera: false }],
            eventToken: 1,
          },
        };
      }
      return undefined;
    },
  });
  await h.flush();

  // Отвечаем через Android action на звонок в канале "ch-new", которого ещё нет в chState.channels.
  await h.win.onAndroidChannelAction({
    kind: "answer_call",
    channelId: "ch-new",
    callId: 404,
    video: false,
  });
  await h.flush();

  assert.equal(h.getEl("channel-view").hidden, false, "#channel-view должен открыться сразу");
  assert.equal(h.getEl("ch-call-stage").hidden, false, "#ch-call-stage должен быть виден ещё до завершения refreshChannels");
  assert.equal(typeof resolveSecondList, "function", "openChannel должен ждать refreshChannels для некэшированного чата");

  resolveSecondList([
    { id: "ch-new", name: "Бабушка", unread: 0, lastText: null, lastTimeMs: null, activeCall: null },
  ]);
  await h.flush();

  assert.equal(h.getEl("channel-view").hidden, false);
  assert.equal(h.getEl("ch-call-stage").hidden, false, "#ch-call-stage должен оставаться видимым после refreshChannels");
  assert.equal(h.getEl("ch-head-title").textContent, "Бабушка");
});

test("прямой видеозвонок не включает UI камеры до camera-changed и сбрасывается при отказе в разрешении", async () => {
  let seenPipBeforeStart = null;
  const h = createHarness({
    isAndroid: true,
    onDirectStart: async () => {
      seenPipBeforeStart = h.getEl("ch-call-self-pip").hidden;
    },
  });
  h.win.DirectCallHost.start = async (joined, opts) => {
    h.directStartCalls.push({ joined, opts });
    seenPipBeforeStart = h.getEl("ch-call-self-pip").hidden;
    h.context.call.mode = "direct";
    h.context.call.me = joined.me;
    h.context.call.directChannelId = opts.channelId;
    h.context.call.directChannelName = opts.channelName;
    h.context.call.directVideo = Boolean(opts.video);
    h.context.call.camera = false;
    // Имитация отказа Android в разрешении на камеру.
    h.win.onDirectCallUpdate?.({
      type: "camera-changed",
      camera: false,
      cameraId: null,
      cameraViewers: 0,
    });
  };
  await h.flush();

  h.getEl("channel-list").children[0].children[0].click();
  await h.flush();
  h.getEl("ch-video-btn").click();
  await h.flush();

  assert.equal(seenPipBeforeStart, true, "self-PiP не должен показываться оптимистично до включения камеры");
  assert.equal(h.getEl("ch-call-self-pip").hidden, true, "self-PiP должен быть скрыт при отказе");
  assert.equal(h.getEl("ch-call-flip").hidden, true, "кнопка поворота камеры должна быть скрыта при отказе");
  assert.equal(h.getEl("ch-call-cam-btn").classList.contains("active"), false, "кнопка камеры не должна быть активной");
});

test("channel-call-host-switch сохраняет длительность, непрочитанные, аватар, mute и текущую камеру", async () => {
  const realNow = Date.now;
  let fakeNow = 1_000_000;
  Date.now = () => fakeNow;
  const paintedAvatars = [];
  try {
    const h = createHarness({
      isAndroid: true,
      onInvoke: async (cmd, args) => {
        if (cmd === "get_profile") {
          return { userId: "u-ivan", deviceId: "d-pc", name: "Иван", simpleMode: false, backgroundEnabled: true };
        }
        if (cmd === "list_channels") {
          return [
            { id: "ch-a", name: "Мама", unread: 0, lastText: null, lastTimeMs: null, activeCall: null },
            { id: "ch-b", name: "Брат", unread: 0, lastText: null, lastTimeMs: null, activeCall: null },
          ];
        }
        if (cmd === "get_channel_messages") return [];
        if (cmd === "channels_presence_config") return "{}";
        if (cmd === "start_channel_call") {
          return {
            callId: args.channelId === "ch-a" ? 401 : 402,
            channelId: args.channelId,
            channelName: args.channelId === "ch-a" ? "Мама" : "Брат",
            video: Boolean(args.video),
            hosting: true,
            joined: {
              me: { id: 1, name: "Иван", muted: false, deafened: false },
              peers: [{ id: 2, name: "Мама", muted: false, deafened: false, camera: false }],
              eventToken: 1,
            },
          };
        }
        if (cmd === "switch_channel_call_host") {
          return {
            me: { id: 1, name: "Иван", muted: false, deafened: false },
            peers: [{ id: 22, name: "Мама", muted: false, deafened: false, camera: false }],
            eventToken: 2,
          };
        }
        return undefined;
      },
    });
    h.context.paintAvatar = (el, name, url) => {
      el.textContent = (name || "?")[0];
      if (el === h.getEl("ch-call-avatar")) paintedAvatars.push(url || null);
    };
    await h.flush();

    // Случай A: видеозвонок, но пользователь выключил камеру до host-switch.
    h.getEl("channel-list").children[0].children[0].click();
    await h.flush();
    h.getEl("ch-video-btn").click();
    await h.flush();

    fakeNow += 15_000;
    h.win.onDirectCallUpdate({ type: "peer-avatar", id: 2, url: "data:image/jpeg;base64,abc" });
    h.win.onDirectCallUpdate({ type: "local-status", muted: true, deafened: true });
    h.win.onDirectCallUpdate({ type: "camera-changed", camera: false, cameraId: "back", cameraViewers: 0 });
    await h.emit("channel-message", {
      id: 99,
      channelId: "ch-a",
      senderId: "u-mom",
      deviceId: "d-phone",
      senderName: "Мама",
      deviceLabel: "",
      timeMs: 5000,
      text: "Не слышно?",
      status: "delivered",
    });
    await h.flush();

    assert.equal(h.getEl("ch-call-timer").textContent, "00:15");
    assert.equal(h.getEl("ch-call-unread").textContent, "1");
    assert.equal(h.getEl("ch-call-self-pip").hidden, true);
    paintedAvatars.length = 0;

    await h.emit("channel-call-host-switch", {
      channelId: "ch-a",
      callId: 401,
      hostInvite: "poi-mom-wifi",
    });
    await h.flush();

    const lastStartA = h.directStartCalls[h.directStartCalls.length - 1];
    assert.equal(lastStartA.opts.video, false, "host-switch должен передавать текущее состояние камеры (false), а не исходное started.video");
    assert.equal(h.getEl("ch-call-self-pip").hidden, true, "камера должна остаться выключенной");
    assert.equal(h.getEl("ch-call-unread").textContent, "1", "счётчик непрочитанных должен сохраниться");
    assert.equal(h.getEl("ch-call-mic-btn").classList.contains("muted"), true, "состояние muted должно сохраниться");
    assert.equal(h.getEl("ch-call-timer").textContent, "00:15", "connectedAt не должен сбрасываться");
    assert.equal(paintedAvatars.at(-1), "data:image/jpeg;base64,abc", "peerAvatar должен сохраниться");

    // Случай B: аудиозвонок, но пользователь включил камеру до host-switch.
    h.getEl("ch-call-end-btn").click();
    await h.flush();
    h.getEl("ch-audio-btn").click();
    await h.flush();

    h.win.onDirectCallUpdate({ type: "camera-changed", camera: true, cameraId: "front", cameraViewers: 0 });
    await h.emit("channel-call-host-switch", {
      channelId: "ch-a",
      callId: 401,
      hostInvite: "poi-mom-wifi-2",
    });
    await h.flush();

    const lastStartB = h.directStartCalls[h.directStartCalls.length - 1];
    assert.equal(lastStartB.opts.video, true, "host-switch должен передавать текущее состояние камеры (true), даже если звонок начался как аудио");
    assert.equal(h.getEl("ch-call-self-pip").hidden, false, "камера должна остаться включённой");
  } finally {
    Date.now = realNow;
  }
});

test("мастер разрешений Android отображает шаг fullScreenIntent (API 34+)", async () => {
  let perms = { notifications: true, mic: true, camera: true, battery: true, fullScreenIntent: false };
  const requested = [];
  const h = createHarness({
    isAndroid: true,
    androidBridge: {
      getWizardPermissions: () => JSON.stringify(perms),
      requestWizardStep: (step) => requested.push(step),
    },
  });
  await h.flush();

  h.getEl("open-wizard-btn").click();
  assert.equal(h.getEl("wizard-sheet").hidden, false);
  assert.equal(h.getEl("wiz-step-fsi").hidden, false, "шаг fullScreenIntent должен показаться, когда он не выдан");
  assert.equal(h.getEl("wiz-step-fsi").classList.contains("done"), false);
  assert.equal(h.getEl("wiz-badge-fsi").hidden, true);
  assert.equal(h.getEl("wiz-btn-fsi").hidden, false);
  assert.equal(h.getEl("wiz-done-btn").hidden, true, "кнопка Готово не должна показываться без fullScreenIntent");

  h.getEl("wiz-btn-fsi").click();
  assert.deepEqual(requested, ["fsi"]);

  perms = { notifications: true, mic: true, camera: true, battery: true, fullScreenIntent: true };
  h.win.onAndroidPermissionsChanged();
  assert.equal(h.getEl("wiz-step-fsi").hidden, false, "после выдачи строка остаётся видимой в текущей сессии мастера");
  assert.equal(h.getEl("wiz-step-fsi").classList.contains("done"), true);
  assert.equal(h.getEl("wiz-badge-fsi").hidden, false);
  assert.equal(h.getEl("wiz-btn-fsi").hidden, true);
  assert.equal(h.getEl("wiz-done-btn").hidden, false, "после выдачи всех разрешений показывается кнопка Готово");

  // Повторное открытие на старой сборке без поля fullScreenIntent прячет шаг и разрешает завершение.
  h.getEl("wiz-close").click();
  perms = { notifications: true, mic: true, camera: true, battery: true };
  h.getEl("open-wizard-btn").click();
  assert.equal(h.getEl("wiz-step-fsi").hidden, true);
  assert.equal(h.getEl("wiz-done-btn").hidden, false);
});
