// Проверки WebCodecs без видеокарты и реальных таймеров.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const source = fs.readFileSync(path.join(__dirname, "../ui/screen-view.js"), "utf8");
const flush = () => new Promise((resolve) => setImmediate(resolve));

async function cameraView(options = {}) {
  let time = 10, tick, onPacket, outputs, closed = 0, failures = 0, decoded = 0, channel = null;
  let lastDecoder = null;
  const commands = [];
  class Decoder {
    static async isConfigSupported() { return { supported: options.supported ?? true }; }
    constructor(callbacks) {
      outputs = callbacks;
      this.state = "unconfigured";
      this.decodeQueueSize = 0;
      lastDecoder = this;
    }
    configure() {
      if (options.configureError) throw Error("configure");
      this.state = "configured";
    }
    decode() {
      if (options.decodeError) throw Error("decode");
      decoded++;
    }
    close() { closed++; this.state = "closed"; }
  }
  const canvas = {
    width: 320,
    height: 180,
    getContext: () => ({ drawImage() { if (options.drawError) throw Error("draw"); } }),
  };
  const context = vm.createContext({
    window: { VideoDecoder: Decoder, __TAURI__: { event: {}, core: {
      Channel: class {},
      async invoke(name, args) {
        commands.push({ name, args });
        if (name === "subscribe_camera") {
          channel = args.channel;
          onPacket = args.channel.onmessage;
          await options.subscribe;
        }
      },
    } } },
    VideoDecoder: Decoder, EncodedVideoChunk: class {},
    performance: { now: () => time },
    setInterval: (callback) => { tick = callback; return 1; },
    clearInterval: () => { tick = null; },
    console: { warn() {}, debug() {} },
  });
  vm.runInContext(source, context);
  const view = context.createScreenView({
    peer: 12, canvas, camera: { layer: 0 }, onFrame() {}, onFail() { failures++; },
  });
  await flush();
  return {
    commands, view, canvas,
    get channel() { return channel; },
    get decoder() { return lastDecoder; },
    get decoded() { return decoded; },
    packet: (now, number, keyframe = true) => {
      time = now;
      const bytes = Array(12).fill(0);
      bytes[0] = number; bytes[4] = keyframe ? 1 : 0;
      onPacket(bytes);
    },
    tick: (now) => { time = now; tick?.(); },
    output: (frame) => outputs.output(frame),
    get closed() { return closed; },
    get failures() { return failures; },
  };
}

async function screenJpegView() {
  let onScreenFrame = null;
  const listeners = new Map();
  const img = {
    src: "",
    hidden: true,
    dataset: {},
    addEventListener(type, fn) { listeners.set(type, fn); },
    removeEventListener(type, fn) { if (listeners.get(type) === fn) listeners.delete(type); },
    removeAttribute(attr) { if (attr === "src") this.src = ""; },
  };
  const canvas = { width: 100, height: 100, hidden: false, getContext: () => ({ drawImage() {} }) };
  const context = vm.createContext({
    window: { __TAURI__: {
      event: {
        async listen(name, fn) {
          if (name === "screen-frame") onScreenFrame = fn;
          return () => {};
        },
      },
      core: {
        Channel: class {},
        convertFileSrc: (path, proto) => `${proto}://${path}`,
        async invoke() {},
      },
    } },
    performance: { now: () => 0 },
    setInterval: () => 1,
    clearInterval: () => {},
    console: { warn() {}, debug() {} },
  });
  vm.runInContext(source, context);
  const view = context.createScreenView({ peer: 7, canvas, img, onFrame() {}, onFail() {} });
  await flush();
  return {
    view, img,
    emitFrame: (payload) => onScreenFrame({ payload }),
    fireError: () => listeners.get("error")?.(),
  };
}

test("камера переживает паузу и перезапускает декодер при зависании без вечного отказа", async () => {
  const view = await cameraView();
  view.packet(10, 0);
  view.tick(6000);
  assert.equal(view.failures, 0);
  assert.equal(view.closed, 0);
  view.packet(7010, 1);
  view.tick(7050);
  assert.equal(view.failures, 0);
  for (let i = 2; i <= 6; i++) view.packet(6010 + i * 1000, i);
  view.tick(12100);
  assert.equal(view.failures, 0);
  assert.equal(view.closed, 1);
  assert(view.commands.some((c) => c.name === "request_camera_keyframe"));
  view.view.stop();
  assert.equal(view.closed, 1);
});

test("VideoFrame закрывается при ошибке холста", async () => {
  const view = await cameraView({ drawError: true });
  view.packet(10, 0);
  let closed = false;
  assert.throws(() => view.output({ displayWidth: 2, displayHeight: 2, close() { closed = true; } }));
  assert.equal(closed, true);
  view.view.stop();
});

test("запоздалая подписка камеры отзывается тем же токеном", async () => {
  let finish;
  const view = await cameraView({ subscribe: new Promise((resolve) => { finish = resolve; }) });
  view.view.stop();
  const count = view.commands.length;
  finish();
  await flush();
  assert.equal(view.commands.length, count + 1);
  assert.equal(view.commands.at(-1).name, "unsubscribe_camera");
  assert.equal(view.commands.at(-1).args.token, view.commands[0].args.token);
});

for (const option of ["configureError", "decodeError"]) {
  test(`синхронная ошибка ${option} освобождает декодер и запрашивает опорный кадр`, async () => {
    const view = await cameraView({ [option]: true });
    for (let number = 0; number < 3; number++) view.packet(1000 + number * 1000, number);
    assert.equal(view.closed, 3);
    assert.equal(view.failures, 0);
    assert(view.commands.some((c) => c.name === "request_camera_keyframe"));
    view.tick(7000);
    assert.equal(view.failures, 0);
    view.view.stop();
  });
}

test("камера вызывает onFail только когда WebCodecs не поддерживается", async () => {
  const view = await cameraView({ supported: false });
  assert.equal(view.failures, 1);
  view.view.stop();
});

test("ожидание опорного кадра не срабатывает как зависание декодера", async () => {
  const view = await cameraView();
  for (let i = 0; i <= 7; i++) {
    view.packet(1000 + i * 1000, i, false);
    view.tick(1500 + i * 1000);
  }
  assert.equal(view.decoded, 0);
  assert.equal(view.failures, 0);
  assert.equal(view.closed, 0);
  view.view.stop();
});

test("переполнение decodeQueueSize сбрасывает поток до опорного кадра", async () => {
  const view = await cameraView();
  view.packet(1000, 0, true);
  assert.equal(view.decoded, 1);
  view.decoder.decodeQueueSize = 5;
  view.packet(1100, 1, false);
  assert.equal(view.decoded, 1);
  assert(view.commands.some((c) => c.name === "request_camera_keyframe"));
  view.view.stop();
});

test("stop очищает обработчик канала и сбрасывает размеры холста", async () => {
  const view = await cameraView();
  assert.equal(typeof view.channel.onmessage, "function");
  view.view.stop();
  assert.equal(view.channel.onmessage, null);
  assert.equal(view.canvas.width, 0);
  assert.equal(view.canvas.height, 0);
});

test("ошибка загрузки JPEG продолжает очередь pending", async () => {
  const view = await screenJpegView();
  view.emitFrame({ id: 7, n: 1, width: 640, height: 360 });
  assert.equal(view.img.src, "screen://7/1");
  view.emitFrame({ id: 7, n: 2, width: 640, height: 360 });
  assert.equal(view.img.src, "screen://7/1");
  view.fireError();
  assert.equal(view.img.src, "screen://7/2");
  view.view.stop();
});
