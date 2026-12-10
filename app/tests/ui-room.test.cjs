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
      avatars: new Map(), checkName: () => true, $: () => ({}), renderJoin() {},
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
