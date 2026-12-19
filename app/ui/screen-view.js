// Показ чужого экрана (см. src/screen.rs) и камеры (src/camera.rs). Общий
// для окна просмотра на компьютере (viewer.js), слоя просмотра на телефоне
// и плиток участников с камерой (app.js).
//
// Основной путь: кадры H.264 приходят в канал как есть и декодируются
// видеокартой (WebCodecs) прямо на холст. Если декодера нет или он не
// справился — запасной путь (только для экрана): кадры декодирует Rust в
// JPEG, о новом кадре приходит событие screen-frame, а картинка загружается
// по адресу screen://. Камере запасной путь не нужен: WebCodecs есть и в
// WebView2, и в WebView Android; без него плитка просто покажет аватарку.
//
// camera: { layer } — показывать камеру участника в слое layer (0 — для
// маленькой плитки); слой меняется методом setLayer без перезапуска.

let nextCameraToken = 1;
let webCodecsSupport = null;

function webCodecsWorks() {
  if (!webCodecsSupport) {
    webCodecsSupport = (async () => {
      if (!("VideoDecoder" in window)) return false;
      try {
        const support = await VideoDecoder.isConfigSupported({ codec: "avc1.42E01F" });
        return support.supported === true;
      } catch {
        return false;
      }
    })();
  }
  return webCodecsSupport;
}

function createScreenView({ peer, canvas, img, onFrame, onFail, camera = null }) {
  const { listen } = window.__TAURI__.event;
  const { invoke, convertFileSrc, Channel } = window.__TAURI__.core;

  // [номер кадра u32][опорный u8][ширина u16][высота u16][вид u8][слой u8]
  const VIDEO_HEADER = 11;
  const ctx = canvas.getContext("2d", { alpha: false });
  const timers = [];
  let stopped = false;
  let unlisten = null;
  let channel = null;
  const token = camera ? nextCameraToken++ : null;

  // --- Основной путь: WebCodecs ---

  let decoder = null;
  let codec = null;
  let expected = null; // номер следующего кадра
  let waitingKeyframe = true;
  let lastAsk = 0;
  let lastOutput = 0;
  let firstPacket = null;
  let lastPacket = null;
  let failures = 0;
  let direct = false;

  function toBytes(message) {
    if (message instanceof ArrayBuffer) return new Uint8Array(message);
    if (ArrayBuffer.isView(message)) {
      return new Uint8Array(message.buffer, message.byteOffset, message.byteLength);
    }
    return Uint8Array.from(message);
  }

  // Кодек вида avc1.PPCCLL — из SPS опорного кадра (профиль, ограничения, уровень).
  function codecFromSps(data) {
    for (let i = 0; i + 7 < data.length; i++) {
      const startCode = data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1;
      if (startCode && (data[i + 3] & 0x1f) === 7) {
        const hex = (b) => b.toString(16).padStart(2, "0").toUpperCase();
        return `avc1.${hex(data[i + 4])}${hex(data[i + 5])}${hex(data[i + 6])}`;
      }
    }
    return null;
  }

  function askKeyframe() {
    waitingKeyframe = true;
    const now = performance.now();
    if (now - lastAsk > 500) {
      lastAsk = now;
      invoke(camera ? "request_camera_keyframe" : "request_keyframe", { id: peer }).catch(() => {});
    }
  }

  function onDecoded(frame) {
    try {
      if (stopped || !direct) return;
      lastOutput = performance.now();
      failures = 0;
      if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
        canvas.width = frame.displayWidth;
        canvas.height = frame.displayHeight;
      }
      ctx.drawImage(frame, 0, 0);
      canvas.hidden = false;
      onFrame(frame.displayWidth, frame.displayHeight);
    } finally {
      frame.close();
    }
  }

  function closeDecoder() {
    const old = decoder;
    decoder = null;
    codec = null;
    if (old && old.state !== "closed") old.close();
  }

  function resetCameraDecoder() {
    closeDecoder();
    expected = null;
    firstPacket = null;
    lastPacket = null;
    askKeyframe();
  }

  function onDecoderError(error) {
    console.warn("декодер:", error);
    failures += 1;
    if (camera) {
      resetCameraDecoder();
    } else {
      closeDecoder();
      expected = null;
      if (failures >= 3) useJpeg("декодер видеокарты выдаёт ошибки").catch(onStartError);
      else askKeyframe();
    }
  }

  function configure(newCodec) {
    closeDecoder();
    const next = new VideoDecoder({
      output: onDecoded,
      error: (error) => { if (decoder === next) onDecoderError(error); },
    });
    decoder = next;
    // Без description декодер получает поток Annex B от OpenH264.
    try {
      next.configure({ codec: newCodec, optimizeForLatency: true });
      codec = newCodec;
    } catch (error) {
      closeDecoder();
      throw error;
    }
  }

  function onPacket(message) {
    if (!direct || stopped) return;
    const packet = toBytes(message);
    if (packet.length <= VIDEO_HEADER) return;
    const view = new DataView(packet.buffer, packet.byteOffset, packet.byteLength);
    const frameNo = view.getUint32(0, true);
    const keyframe = packet[4] !== 0;
    const data = packet.subarray(VIDEO_HEADER);
    const now = performance.now();

    // Пропущенный кадр ломает все следующие до опорного.
    const gap = expected !== null && frameNo !== expected;
    if (!keyframe && (waitingKeyframe || gap || !decoder)) {
      askKeyframe();
      return;
    }
    // Переполнение очереди декодера: сбрасываем поток до следующего опорного кадра.
    if (!keyframe && decoder && decoder.decodeQueueSize > 3) {
      askKeyframe();
      return;
    }
    expected = (frameNo + 1) >>> 0;
    try {
      if (keyframe) {
        const spsCodec = codecFromSps(data) ?? codec ?? "avc1.42E01F";
        if (!decoder || decoder.state === "closed" || spsCodec !== codec) configure(spsCodec);
        waitingKeyframe = false;
      }
      decoder.decode(
        new EncodedVideoChunk({
          type: keyframe ? "key" : "delta",
          timestamp: Math.round(now * 1000),
          data,
        }),
      );
      if (lastPacket === null || now - lastPacket >= 2000) firstPacket = now;
      lastPacket = now;
    } catch (e) {
      onDecoderError(e);
    }
  }

  // Страховка: кадры идут, а на экране ничего — переходим на JPEG (или перезапуск для камеры).
  timers.push(
    setInterval(() => {
      if (!direct || firstPacket === null) return;
      const now = performance.now();
      const since = Math.max(firstPacket, lastOutput);
      if (lastPacket > lastOutput && now - since > 4000 && now - lastPacket < 2000) {
        if (camera) resetCameraDecoder();
        else useJpeg("видеокарта не показала ни кадра").catch(onStartError);
      }
    }, 1000),
  );

  // --- Запасной путь: JPEG ---

  let jpeg = false;
  let loading = false;
  let pending = null;

  function load(frame) {
    loading = true;
    img.src = convertFileSrc(`${peer}/${frame.n}`, "screen");
    img.dataset.width = frame.width;
    img.dataset.height = frame.height;
  }

  function onLoad() {
    loading = false;
    if (stopped) return;
    img.hidden = false;
    onFrame(Number(img.dataset.width), Number(img.dataset.height));
    if (pending) {
      const next = pending;
      pending = null;
      load(next);
    }
  }

  function onError() {
    loading = false;
    if (stopped || !pending) return;
    const next = pending;
    pending = null;
    load(next);
  }

  img?.addEventListener("load", onLoad);
  img?.addEventListener("error", onError);

  if (!camera) {
    listen("screen-frame", ({ payload }) => {
      if (!jpeg || stopped || payload.id !== peer) return;
      if (loading) pending = payload;
      else load(payload);
    }).then((stop) => {
      if (stopped) stop();
      else unlisten = stop;
    });
  }

  async function useJpeg(reason) {
    if (jpeg || stopped) return;
    direct = false;
    for (const timer of timers.splice(0)) clearInterval(timer);
    if (channel) {
      channel.onmessage = null;
      channel = null;
    }
    closeDecoder();
    canvas.hidden = true;
    if (camera) {
      // Камеру через JPEG не показываем: плитка вернётся к аватарке.
      console.warn(`камера ${peer} не показывается: ${reason ?? "нет WebCodecs"}`);
      unsubscribeCamera();
      onFail?.();
      return;
    }
    if (reason) console.warn(`переключаюсь на JPEG: ${reason}`);
    jpeg = true;
    await invoke("subscribe_screen", { id: peer, direct: false, channel: new Channel() });
  }

  function unsubscribeCamera() {
    invoke("unsubscribe_camera", { id: peer, token }).catch((e) => console.debug("закрытие камеры:", e));
  }

  async function start() {
    if (await webCodecsWorks()) {
      if (stopped) return;
      direct = true;
      channel = new Channel();
      channel.onmessage = onPacket;
      if (camera) {
        await invoke("subscribe_camera", { id: peer, layer: camera.layer, token, channel });
        if (stopped || !direct) unsubscribeCamera();
      } else {
        await invoke("subscribe_screen", { id: peer, direct: true, channel });
      }
    } else {
      await useJpeg();
    }
  }

  function onStartError(e) {
    if (stopped) return;
    console.warn("просмотр не начался:", e);
    onFail?.();
  }
  start().catch(onStartError);

  return {
    // Камера: другой слой (плитка стала больше или меньше). Сервер
    // переключит на опорном кадре нового слоя — картинка не пропадёт.
    setLayer(layer) {
      if (!camera || stopped || layer === camera.layer) return;
      camera.layer = layer;
      invoke("set_camera_layer", { id: peer, layer, token }).catch(() => {});
    },
    // Перестать показывать. Экран: кадры перестанут приходить, когда Rust
    // забудет подписку (`stop_watching`); камера отписывается сама.
    stop() {
      if (camera && !stopped) unsubscribeCamera();
      stopped = true;
      direct = false;
      jpeg = false;
      if (channel) {
        channel.onmessage = null;
        channel = null;
      }
      for (const timer of timers.splice(0)) clearInterval(timer);
      unlisten?.();
      unlisten = null;
      img?.removeEventListener("load", onLoad);
      img?.removeEventListener("error", onError);
      pending = null;
      loading = false;
      closeDecoder();
      canvas.hidden = true;
      canvas.width = 0;
      canvas.height = 0;
      if (img) {
        img.hidden = true;
        img.removeAttribute("src");
      }
    },
  };
}
