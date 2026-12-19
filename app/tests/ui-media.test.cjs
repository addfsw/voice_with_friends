const { readFileSync } = require("node:fs");
const { join } = require("node:path");
const test = require("node:test");
const assert = require("node:assert/strict");
const vm = require("node:vm");

const app = readFileSync(join(__dirname, "../ui/app.js"), "utf8");

// Загружаем настоящие обработчики без запуска Tauri и без запроса доступа к устройствам.
function section(first, after) {
  const begin = app.indexOf(first);
  const end = app.indexOf(after, begin);
  assert(begin >= 0 && end > begin, `Не найден обработчик ${first}`);
  return app.slice(begin, end);
}

const handlers =
  section("let cameraPermission = null;", "// Какую камеру включать") +
  section("const micTest = {", "const selectAudioRoute");

function deferred() {
  let resolve;
  const promise = new Promise((accept) => { resolve = accept; });
  return { resolve, promise };
}

function fixture(backend) {
  const events = [];
  const clicks = new Map();
  const node = {
    classList: { add() {}, remove() {}, toggle() {} },
    style: {},
  };
  let timers = 0;
  const context = vm.createContext({
    $: (id) => ({
      ...node, addEventListener: (type, fn) => { if (type === "click") clicks.set(id, fn); },
    }),
    document: { querySelector: () => node },
    window: {}, store: { get: () => "" }, call: { me: { id: 1 }, camera: false },
    join: { busy: false }, roomsBusy: false, formValues: () => ({}), audioRoute: () => "auto",
    setInterval: () => ++timers, clearInterval() {}, isAndroid: true,
    console, capitalized: String, errorText: String, toast: (text) => events.push(`toast:${text}`),
    androidBridge: {
      startCamera: (front) => events.push(`nativeStart:${front}`),
      stopCamera: () => events.push("nativeStop"),
      callEnded: () => events.push("callEnded"),
      prepareCall: () => events.push("prepare"),
    },
    invoke: (name, args) => {
      events.push(args?.id ? `${name}:${args.id}` : name);
      return backend(name, args);
    },
    renderPeers: () => events.push("render"),
  });
  vm.runInContext(handlers, context);
  return { context, events, clicks, state: (value) => vm.runInContext(value, context) };
}

test("при переключении камеры последний старт получает устройство после остановки прежнего", async () => {
  const entered = deferred();
  const opened = deferred();
  const { context, events } = fixture(async (name, args) => {
    if (name === "start_camera" && args.id === "front") {
      entered.resolve();
      await opened.promise;
    }
  });
  const first = context.startCamera("front", true);
  await entered.promise;
  const second = context.startCamera("back", true);
  opened.resolve();
  await Promise.all([first, second]);
  assert.equal(context.call.camera, true);
  assert.equal(context.call.cameraId, "back");
  assert.deepEqual(events, [
    "start_camera:front", "nativeStop", "stop_camera", "start_camera:back", "nativeStart:false", "render",
  ]);
});

test("ошибка Android-камеры останавливает только сообщивший о ней запуск", async () => {
  const { context, events, state } = fixture(async () => {});
  const tokens = [];
  context.androidBridge.startCamera = (_, token) => tokens.push(token);
  await context.startCamera("front", true);
  await context.startCamera("back", true);
  assert.notEqual(tokens[0], tokens[1]);
  context.window.onAndroidCameraError(tokens[0]);
  assert.equal(context.call.camera, true);
  context.window.onAndroidCameraError(tokens[1]);
  await state("cameraCommands");
  assert.equal(context.call.camera, false);
  assert.equal(events.filter((e) => e === "stop_camera").length, 1);
  assert(events.includes("toast:Не удалось включить камеру телефона"));
});

test("камера, открывшаяся после выхода, сразу освобождается", async () => {
  const entered = deferred();
  const opened = deferred();
  const { context, events } = fixture(async (name) => {
    if (name === "start_camera") {
      entered.resolve();
      await opened.promise;
    }
  });
  const pending = context.startCamera("front", true);
  await entered.promise;
  context.call.me = null;
  opened.resolve();
  await pending;
  assert.deepEqual(events, ["start_camera:front", "nativeStop", "stop_camera"]);
  assert.equal(context.call.camera, false);
});

test("отмена при входе и следующий тест не выключают звук звонка", async () => {
  const entered = deferred();
  const opened = deferred();
  let first = true;
  const { context, events, state } = fixture(async (name) => {
    if (name === "mic_test_start" && first) {
      first = false;
      entered.resolve();
      await opened.promise;
    }
  });
  context.call.me = null;
  const pending = context.startMicTest();
  await entered.promise;
  const stopping = context.stopMicTest(false);
  const next = context.startMicTest();
  opened.resolve();
  await Promise.all([pending, stopping, next]);
  assert.deepEqual(events, ["prepare", "mic_test_start", "mic_test_stop", "prepare", "mic_test_start"]);
  assert(state("micTest.timer"));
  await context.stopMicTest(false);
  assert(!state("micTest.timer"));
  assert(!events.includes("callEnded"));
});

test("повторное нажатие во время запуска отменяет проверку микрофона", async () => {
  const entered = deferred();
  const opened = deferred();
  const { context, events, clicks, state } = fixture(async (name) => {
    if (name === "mic_test_start") {
      entered.resolve();
      await opened.promise;
    }
  });
  context.call.me = null;
  clicks.get("mic-test-btn")();
  await entered.promise;
  clicks.get("mic-test-btn")();
  opened.resolve();
  await state("micTest.pending");
  assert.deepEqual(events, ["prepare", "mic_test_start", "callEnded", "mic_test_stop"]);
  assert(!state("micTest.timer"));
  assert.equal(state("micTest.starting"), false);
});

test("отказ в разрешении на камеру Android в прямом звонке отправляет camera-changed false", async () => {
  const { context, events } = fixture(async () => {});
  const updates = [];
  context.call.mode = "direct";
  context.call.camera = true;
  context.call.cameraId = "front";
  context.window.onDirectCallUpdate = (e) => updates.push({ ...e });
  context.androidBridge.requestCameraPermission = () => {
    events.push("askPerm");
    Promise.resolve().then(() => context.window.onAndroidCamera(false));
  };

  await context.startCamera("front", false);

  assert.equal(context.call.camera, false);
  assert.deepEqual(updates, [
    { type: "camera-changed", camera: false, cameraId: null, cameraViewers: 0 },
  ]);
  assert(events.includes("askPerm"));
  assert(events.some((e) => e.startsWith("toast:Без разрешения на камеру")));
  assert(!events.some((e) => e.startsWith("start_camera")));
});
