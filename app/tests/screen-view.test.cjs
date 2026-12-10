// Проверки WebCodecs без видеокарты и реальных таймеров.
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const source = fs.readFileSync(path.join(__dirname, "../ui/screen-view.js"), "utf8");
const flush = () => new Promise((resolve) => setImmediate(resolve));

async function cameraView(options = {}) {
  let time = 10, tick, onPacket, outputs, closed = 0, failures = 0;
  const commands = [];
  class Decoder {
    static async isConfigSupported() { return { supported: true }; }
    constructor(callbacks) { outputs = callbacks; this.state = "unconfigured"; }
    configure() {
      if (options.configureError) throw Error("configure");
      this.state = "configured";
    }
    decode() {
      if (options.decodeError) throw Error("decode");
    }
    close() { closed++; this.state = "closed"; }
  }
  const canvas = { getContext: () => ({ drawImage() { if (options.drawError) throw Error("draw"); } }) };
  const context = vm.createContext({
    window: { VideoDecoder: Decoder, __TAURI__: { event: {}, core: {
      Channel: class {},
      async invoke(name, args) {
        commands.push({ name, args });
        if (name === "subscribe_camera") {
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
  return { commands, view, packet: (now, number) => {
    time = now;
    const bytes = Array(12).fill(0);
    bytes[0] = number; bytes[4] = 1;
    onPacket(bytes);
  }, tick: (now) => { time = now; tick?.(); },
  output: (frame) => outputs.output(frame),
  get closed() { return closed; }, get failures() { return failures; } };
}

test("камера переживает паузу и отсчитывает зависание с возобновления пакетов", async () => {
  const view = await cameraView();
  view.packet(10, 0);
  view.tick(6000);
  assert.equal(view.failures, 0);
  view.packet(7010, 1);
  view.tick(7050);
  assert.equal(view.failures, 0);
  for (let i = 2; i <= 6; i++) view.packet(6010 + i * 1000, i);
  view.tick(12100);
  assert.equal(view.failures, 1);
  assert.equal(view.closed, 1);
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
  test(`синхронная ошибка ${option} освобождает декодер`, async () => {
    const view = await cameraView({ [option]: true });
    for (let number = 0; number < 3; number++) view.packet(1000 + number * 1000, number);
    assert.equal(view.closed, 3);
    assert.equal(view.failures, 1);
    view.tick(7000);
    assert.equal(view.failures, 1);
    view.view.stop();
  });
}
