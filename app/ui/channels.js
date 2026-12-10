// Логика приватных каналов, простого режима, QR-приглашений и звонков из чатов.

(() => {
  const chState = {
    profile: null,
    channels: [],
    activeChannelId: null,
    messages: new Map(), // channelId -> StoredMessage[]
    homeTab: store.get("homeTab", "chats"),
    activeCall: null, // { callId, channelId, channelName, video }
    incomingCall: null, // ActiveChannelCall
    qrChannelId: null,
    qrInviteCode: "",
    qrDeepLink: "",
    deviceSyncCode: "",
    ringTimer: null,
    ringCtx: null,
    nameSyncTimer: null,
  };

  function isOnWifi() {
    if (!isAndroid || !androidBridge?.networkType) return true;
    const net = androidBridge.networkType();
    return net === "wifi";
  }

  function applySimpleMode(enabled) {
    document.documentElement.classList.toggle("simple-mode", Boolean(enabled));
    const toggle = $("simple-mode-toggle");
    if (toggle) toggle.checked = Boolean(enabled);
    if (enabled) {
      selectHomeTab("chats", false);
    }
  }

  function selectHomeTab(tab, persist = true) {
    chState.homeTab = tab === "rooms" && !chState.profile?.simpleMode ? "rooms" : "chats";
    if (persist) store.set("homeTab", chState.homeTab);
    for (const btn of document.querySelectorAll("#home-tabs button")) {
      btn.classList.toggle("active", btn.dataset.homeTab === chState.homeTab);
    }
    $("chats-panel").hidden = chState.homeTab !== "chats";
    $("rooms-panel").hidden = chState.homeTab !== "rooms";
  }

  for (const btn of document.querySelectorAll("#home-tabs button")) {
    btn.addEventListener("click", () => selectHomeTab(btn.dataset.homeTab));
  }

  function syncAndroidPresence() {
    if (!androidBridge?.syncPresence) return;
    invoke("channels_presence_config")
      .then((cfg) => {
        const enabled = chState.profile?.backgroundEnabled ?? true;
        androidBridge.syncPresence(cfg, Boolean(enabled));
      })
      .catch(() => {});
  }

  function formatTime(ms) {
    if (!ms) return "";
    const d = new Date(ms);
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
  }

  function updatePresenceUi() {
    const enabled = chState.profile?.backgroundEnabled ?? true;
    $("presence-pill")?.classList.toggle("off", !enabled);
    const label = $("presence-text");
    if (label) {
      label.textContent = enabled ? "На связи" : "Фон выключен";
    }
    const bgToggle = $("bg-presence-toggle");
    if (bgToggle) bgToggle.checked = Boolean(enabled);
  }

  function renderChannelsList() {
    const list = $("channel-list");
    const empty = $("chats-empty");
    const unreadBadge = $("chats-unread");
    if (!list) return;

    const totalUnread = chState.channels.reduce((sum, c) => sum + (c.unread || 0), 0);
    if (unreadBadge) {
      unreadBadge.hidden = totalUnread === 0;
      unreadBadge.textContent = totalUnread > 99 ? "99+" : String(totalUnread);
    }

    list.innerHTML = "";
    empty.hidden = chState.channels.length > 0;
    const isSimple = Boolean(chState.profile?.simpleMode);

    for (const ch of chState.channels) {
      const li = document.createElement("li");
      li.className = `channel-card${ch.activeCall ? " has-call" : ""}`;

      const main = document.createElement("div");
      main.className = "channel-card-main";
      main.addEventListener("click", () => openChannel(ch.id));

      const av = document.createElement("div");
      av.className = "channel-avatar";
      paintAvatar(av, ch.name, null);

      const body = document.createElement("div");
      body.className = "channel-body";

      const top = document.createElement("div");
      top.className = "channel-top";
      const nameEl = document.createElement("span");
      nameEl.className = "channel-name";
      nameEl.textContent = ch.name;
      const timeEl = document.createElement("span");
      timeEl.className = "channel-time";
      timeEl.textContent = formatTime(ch.lastTimeMs);
      top.append(nameEl, timeEl);

      const bottom = document.createElement("div");
      bottom.className = "channel-bottom";
      const preview = document.createElement("span");
      preview.className = "channel-preview";
      preview.textContent = ch.lastText || "Нет сообщений";
      bottom.append(preview);
      if (ch.unread > 0) {
        const badge = document.createElement("span");
        badge.className = "channel-unread";
        badge.textContent = ch.unread > 99 ? "99+" : String(ch.unread);
        bottom.append(badge);
      }

      body.append(top, bottom);
      main.append(av, body);
      li.append(main);

      if (ch.activeCall) {
        const joinBtn = document.createElement("button");
        joinBtn.type = "button";
        joinBtn.className = "channel-call-join";
        joinBtn.prepend(icon(ch.activeCall.video ? "camera" : "phone"));
        joinBtn.append(document.createTextNode(ch.activeCall.video ? "Идёт видеозвонок · Присоединиться" : "Идёт звонок · Присоединиться"));
        joinBtn.addEventListener("click", () => answerIncomingOrJoin(ch.id, ch.activeCall.callId, ch.activeCall.video));
        li.append(joinBtn);
      } else if (isSimple) {
        const row = document.createElement("div");
        row.className = "channel-simple-actions";

        const writeBtn = document.createElement("button");
        writeBtn.type = "button";
        writeBtn.prepend(icon("chat"));
        writeBtn.append("Написать");
        writeBtn.addEventListener("click", () => openChannel(ch.id));

        const videoBtn = document.createElement("button");
        videoBtn.type = "button";
        videoBtn.className = "primary";
        videoBtn.prepend(icon("camera"));
        videoBtn.append("Видеозвонок");
        videoBtn.addEventListener("click", () => startChannelCall(ch.id, true));

        row.append(writeBtn, videoBtn);
        li.append(row);
      } else {
        const footer = document.createElement("div");
        footer.className = "channel-card-footer";

        const lock = document.createElement("span");
        lock.className = "channel-e2ee";
        lock.append(icon("lock"), document.createTextNode(ch.group ? "Группа · E2EE" : "Личный чат · E2EE"));

        const actions = document.createElement("div");
        actions.className = "channel-quick-calls";

        const audioBtn = document.createElement("button");
        audioBtn.type = "button";
        audioBtn.className = "btn-sm";
        audioBtn.title = "Аудиозвонок";
        audioBtn.append(icon("phone"));
        audioBtn.addEventListener("click", () => startChannelCall(ch.id, false));

        const videoBtn = document.createElement("button");
        videoBtn.type = "button";
        videoBtn.className = "btn-sm primary";
        videoBtn.prepend(icon("camera"));
        videoBtn.append("Видео");
        videoBtn.addEventListener("click", () => startChannelCall(ch.id, true));

        actions.append(audioBtn, videoBtn);
        footer.append(lock, actions);
        li.append(footer);
      }

      list.append(li);
    }
  }

  async function refreshChannels() {
    try {
      chState.channels = await invoke("list_channels");
      renderChannelsList();
      if (chState.activeChannelId) {
        updateChannelHeaderCallBanner();
      }
      syncAndroidPresence();
    } catch (e) {
      console.warn("Не удалось обновить список чатов", e);
    }
  }

  function currentChannel() {
    return chState.channels.find((c) => c.id === chState.activeChannelId) || null;
  }

  function updateChannelHeaderCallBanner() {
    const ch = currentChannel();
    const banner = $("ch-active-call");
    if (!banner) return;
    banner.hidden = !ch?.activeCall;
  }

  async function openChannel(channelId) {
    chState.activeChannelId = channelId;
    const ch = currentChannel();
    if (!ch) return;

    paintAvatar($("ch-head-avatar"), ch.name, null);
    $("ch-head-title").textContent = ch.name;
    $("ch-head-sub").textContent = ch.group ? "Группа · шифрование E2EE" : "Шифрование E2EE";
    updateChannelHeaderCallBanner();

    try {
      const msgs = await invoke("get_channel_messages", { channelId });
      chState.messages.set(channelId, msgs);
      renderChannelMessages(true);
      await invoke("mark_channel_read", { channelId });
      ch.unread = 0;
      renderChannelsList();
    } catch (e) {
      toast(errorText(e));
    }
    showView("channel");
  }

  function renderChannelMessages(scrollToBottom) {
    const box = $("ch-messages");
    if (!box) return;
    const ch = currentChannel();
    const msgs = chState.messages.get(chState.activeChannelId) || [];
    const myUserId = chState.profile?.userId;
    const isSimple = Boolean(chState.profile?.simpleMode);

    box.innerHTML = "";
    for (const m of msgs) {
      const isMine = m.senderId === myUserId;
      const row = document.createElement("div");
      row.className = `ch-msg-row${isMine ? " mine" : ""}`;

      if (!isMine && ch?.group) {
        const author = document.createElement("span");
        author.className = "ch-msg-author";
        author.textContent = m.senderName;
        row.append(author);
      }

      const bubble = document.createElement("div");
      bubble.className = "ch-msg-bubble";
      bubble.append(document.createTextNode(m.text));

      const meta = document.createElement("div");
      meta.className = "ch-msg-meta";
      const parts = [];
      if (isMine && !isSimple && m.deviceLabel) parts.push(m.deviceLabel);
      parts.push(formatTime(m.timeMs));
      meta.append(document.createTextNode(parts.join(" · ")));
      if (isMine) {
        meta.append(icon(m.status === "delivered" ? "checks" : "check"));
      }
      bubble.append(meta);
      row.append(bubble);
      box.append(row);
    }

    if (scrollToBottom) {
      box.scrollTop = box.scrollHeight;
    }
  }

  $("ch-back-btn").addEventListener("click", () => {
    chState.activeChannelId = null;
    showView("connect");
    refreshChannels();
  });

  $("ch-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && !isAndroid) {
      e.preventDefault();
      $("ch-form").requestSubmit();
    }
  });

  $("ch-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const input = $("ch-input");
    const text = input.value.trim();
    const channelId = chState.activeChannelId;
    if (!text || !channelId) return;
    input.value = "";
    try {
      const msg = await invoke("send_channel_message", { channelId, text });
      const list = chState.messages.get(channelId) || [];
      if (!list.some((m) => m.id === msg.id)) {
        list.push(msg);
        chState.messages.set(channelId, list);
      }
      renderChannelMessages(true);
      refreshChannels();
    } catch (err) {
      input.value = text;
      toast(errorText(err));
    }
  });

  // -------------------------------------------------------------------------
  // Звонки из каналов (в т.ч. поверх игровой комнаты и поверх блокировки)
  // -------------------------------------------------------------------------

  function startRingtone() {
    stopRingtone();
    try {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (!Ctx) return;
      const ctx = new Ctx();
      chState.ringCtx = ctx;
      const beep = () => {
        if (!chState.incomingCall) return;
        const now = ctx.currentTime;
        const osc = ctx.createOscillator();
        const gain = ctx.createGain();
        osc.type = "sine";
        osc.frequency.setValueAtTime(523.25, now);
        osc.frequency.setValueAtTime(659.25, now + 0.16);
        gain.gain.setValueAtTime(0.001, now);
        gain.gain.exponentialRampToValueAtTime(0.14, now + 0.03);
        gain.gain.exponentialRampToValueAtTime(0.001, now + 0.55);
        osc.connect(gain);
        gain.connect(ctx.destination);
        osc.start(now);
        osc.stop(now + 0.58);
      };
      beep();
      chState.ringTimer = setInterval(beep, 2000);
    } catch {
      // Web Audio может быть недоступен до первого касания.
    }
  }

  function stopRingtone() {
    clearInterval(chState.ringTimer);
    chState.ringTimer = null;
    if (chState.ringCtx) {
      chState.ringCtx.close().catch(() => {});
      chState.ringCtx = null;
    }
  }

  function hideIncomingUi() {
    stopRingtone();
    chState.incomingCall = null;
    $("incoming-call-overlay").hidden = true;
    $("gaming-call-banner").hidden = true;
    androidBridge?.dismissIncomingCall?.();
  }

  function showIncomingCall(offer) {
    chState.incomingCall = offer;
    if (call.me && !chState.activeCall) {
      // Пользователь сейчас в игровой комнате — не прерываем игру, показываем баннер.
      $("gaming-call-title").textContent = `Звонит ${offer.callerName}${offer.video ? " (видео)" : ""}`;
      $("gaming-call-sub").textContent = "Ответить и выйти из игровой комнаты?";
      $("gaming-call-banner").hidden = false;
      return;
    }
    if (call.me) return;

    $("inc-kind").textContent = offer.video ? "Входящий видеозвонок" : "Входящий звонок";
    $("inc-name").textContent = offer.callerName;
    paintAvatar($("inc-avatar"), offer.callerName, null);
    $("inc-sub").textContent = offer.video
      ? "При ответе сразу включатся камера и микрофон"
      : "Голосовой звонок";
    $("incoming-call-overlay").hidden = false;
    startRingtone();
  }

  async function enterChannelCallRoom(started) {
    chState.activeCall = {
      callId: started.callId,
      channelId: started.channelId,
      channelName: started.channelName,
      video: started.video,
    };
    const route = started.video && isAndroid ? "speaker" : audioRoute();
    androidBridge?.prepareCall(route);
    await enterRoom(
      started.hosting ? "127.0.0.1" : started.channelId,
      chState.profile?.name || "Участник",
      started.joined,
      started.channelName,
    );
    $("room-title").textContent = started.channelName;
    $("server-label").textContent = started.video ? "видеозвонок · E2EE" : "звонок · E2EE";
    if (started.video && !call.camera) {
      startCamera(store.get("camera", ""), false);
    }
  }

  async function startChannelCall(channelId, video) {
    if (!channelId) return;
    if (call.me) {
      await invoke("disconnect").catch(() => {});
      await invoke("stop_server").catch(() => {});
      leaveRoom(null);
    }
    try {
      await prepareAudio();
      const { input, output } = formValues();
      const started = await invoke("start_channel_call", {
        channelId,
        video,
        onWifi: isOnWifi(),
        input,
        output,
      });
      await enterChannelCallRoom(started);
    } catch (e) {
      androidBridge?.callEnded();
      toast(`Не удалось позвонить: ${errorText(e)}`);
    }
  }

  async function answerIncomingOrJoin(channelId, callId, video) {
    hideIncomingUi();
    if (call.me) {
      await invoke("disconnect").catch(() => {});
      await invoke("stop_server").catch(() => {});
      leaveRoom(null);
    }
    try {
      await prepareAudio();
      const { input, output } = formValues();
      const started = await invoke("answer_channel_call", {
        channelId,
        callId,
        video,
        onWifi: isOnWifi(),
        input,
        output,
      });
      await enterChannelCallRoom(started);
    } catch (e) {
      androidBridge?.callEnded();
      toast(`Не удалось ответить: ${errorText(e)}`);
    }
  }

  $("ch-audio-btn").addEventListener("click", () => startChannelCall(chState.activeChannelId, false));
  $("ch-video-btn").addEventListener("click", () => startChannelCall(chState.activeChannelId, true));
  $("ch-join-call-btn").addEventListener("click", () => {
    const ch = currentChannel();
    if (ch?.activeCall) answerIncomingOrJoin(ch.id, ch.activeCall.callId, ch.activeCall.video);
  });

  $("inc-answer").addEventListener("click", () => {
    if (!chState.incomingCall) return;
    const { channelId, callId, video } = chState.incomingCall;
    answerIncomingOrJoin(channelId, callId, video);
  });

  $("inc-decline").addEventListener("click", async () => {
    const offer = chState.incomingCall;
    hideIncomingUi();
    if (offer) {
      await invoke("decline_channel_call", { channelId: offer.channelId, callId: offer.callId }).catch(() => {});
    }
  });

  $("gaming-call-answer").addEventListener("click", () => {
    if (!chState.incomingCall) return;
    const { channelId, callId, video } = chState.incomingCall;
    answerIncomingOrJoin(channelId, callId, video);
  });

  $("gaming-call-decline").addEventListener("click", () => {
    hideIncomingUi();
  });

  // Вызывается из leaveRoom() в app.js
  window.onChannelCallEnded = async () => {
    const active = chState.activeCall;
    if (!active) return;
    chState.activeCall = null;
    await invoke("end_channel_call", {
      channelId: active.channelId,
      callId: active.callId,
    }).catch(() => {});
    if (chState.activeChannelId === active.channelId || chState.channels.some((c) => c.id === active.channelId)) {
      await openChannel(active.channelId);
    }
    refreshChannels();
  };

  // -------------------------------------------------------------------------
  // QR-приглашения, перенос устройства и удаление канала
  // -------------------------------------------------------------------------

  function renderSvgInto(el, svgMarkup) {
    const parser = new DOMParser();
    const doc = parser.parseFromString(svgMarkup, "image/svg+xml");
    const svg = doc.documentElement;
    el.replaceChildren(document.importNode(svg, true));
  }

  function selectQrTab(tab) {
    for (const btn of document.querySelectorAll("#qr-mode-tabs button")) {
      btn.classList.toggle("active", btn.dataset.qrTab === tab);
    }
    $("qr-pane-create").hidden = tab !== "create";
    $("qr-pane-join").hidden = tab !== "join";
    $("qr-pane-device").hidden = tab !== "device";
    if (tab === "device") loadDeviceSyncQr();
  }

  for (const btn of document.querySelectorAll("#qr-mode-tabs button")) {
    btn.addEventListener("click", () => selectQrTab(btn.dataset.qrTab));
  }

  async function loadDeviceSyncQr() {
    try {
      const res = await invoke("device_sync_invite");
      chState.deviceSyncCode = res.code;
      renderSvgInto($("qr-device-box"), res.qrSvg);
    } catch (e) {
      toast(errorText(e));
    }
  }

  function showQrResult(payload, existing) {
    chState.qrChannelId = payload.channel.id;
    chState.qrInviteCode = payload.inviteCode;
    chState.qrDeepLink = payload.deepLink;
    renderSvgInto($("qr-svg-box"), payload.qrSvg);
    $("qr-create-form").hidden = true;
    $("qr-result").hidden = false;
    $("qr-existing-simple-row").hidden = !existing;
    $("qr-delete-row").hidden = !existing;
  }

  function openQrSheet(tab = "create", existingChannelId = null) {
    chState.qrChannelId = existingChannelId;
    $("qr-create-form").hidden = Boolean(existingChannelId);
    $("qr-result").hidden = true;
    $("qr-mode-tabs").hidden = Boolean(existingChannelId);
    $("qr-title").textContent = existingChannelId ? "Пригласить в чат" : "Новый чат и QR";
    selectQrTab(tab);
    $("qr-sheet").hidden = false;

    if (existingChannelId) {
      const simple = $("qr-existing-simple").checked;
      invoke("channel_invite", { channelId: existingChannelId, simple })
        .then((res) => showQrResult(res, true))
        .catch((e) => toast(errorText(e)));
    } else {
      $("qr-ch-name").value = "";
      $("qr-ch-group").checked = false;
    }
  }

  $("qr-close").addEventListener("click", () => {
    $("qr-sheet").hidden = true;
  });

  $("ch-new-btn").addEventListener("click", () => openQrSheet("create"));
  $("ch-empty-new").addEventListener("click", () => openQrSheet("create"));
  $("ch-empty-join").addEventListener("click", () => openQrSheet("join"));
  $("open-device-sync-link").addEventListener("click", () => openQrSheet("device"));
  $("open-device-sync-btn").addEventListener("click", () => {
    closeSettings();
    openQrSheet("device");
  });
  $("ch-qr-btn").addEventListener("click", () => {
    if (chState.activeChannelId) openQrSheet("create", chState.activeChannelId);
  });

  $("qr-existing-simple").addEventListener("change", () => {
    if (!chState.qrChannelId) return;
    invoke("channel_invite", {
      channelId: chState.qrChannelId,
      simple: $("qr-existing-simple").checked,
    })
      .then((res) => showQrResult(res, true))
      .catch((e) => toast(errorText(e)));
  });

  $("qr-create-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const name = $("qr-ch-name").value.trim();
    const group = $("qr-ch-group").checked;
    const simple = $("qr-ch-simple").checked;
    try {
      const res = await invoke("create_channel", { name, group, simple });
      await refreshChannels();
      showQrResult(res, false);
    } catch (err) {
      toast(errorText(err));
    }
  });

  $("qr-copy-link").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(chState.qrDeepLink || chState.qrInviteCode);
      toast("Ссылка скопирована");
    } catch {
      toast("Не удалось скопировать");
    }
  });

  $("qr-share-link").addEventListener("click", async () => {
    const text = `Подключайся ко мне в Поигрулькиных: ${chState.qrDeepLink || chState.qrInviteCode}`;
    if (androidBridge?.share) {
      androidBridge.share(text);
    } else {
      try {
        await navigator.clipboard.writeText(text);
        toast("Текст приглашения скопирован");
      } catch {
        toast("Не удалось скопировать");
      }
    }
  });

  $("qr-device-copy").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(chState.deviceSyncCode);
      toast("Код переноса скопирован");
    } catch {
      toast("Не удалось скопировать");
    }
  });

  $("qr-delete-channel").addEventListener("click", async () => {
    if (!chState.qrChannelId) return;
    const id = chState.qrChannelId;
    try {
      await invoke("delete_channel", { channelId: id });
      $("qr-sheet").hidden = true;
      if (chState.activeChannelId === id) {
        chState.activeChannelId = null;
        showView("connect");
      }
      await refreshChannels();
      toast("Чат удалён с этого устройства");
    } catch (e) {
      toast(errorText(e));
    }
  });

  async function processCodeInput(raw) {
    const text = raw?.trim();
    if (!text) return;
    try {
      if (text.includes("poidev-")) {
        const res = await invoke("apply_device_sync", { code: text });
        chState.profile = res.profile;
        if (res.profile.name && !$("name").value.trim()) {
          $("name").value = res.profile.name;
          store.set("name", res.profile.name);
          renderWho();
        }
        $("qr-sheet").hidden = true;
        await refreshChannels();
        toast(`Профиль перенесён · добавлено чатов: ${res.addedChannels}`);
      } else {
        const res = await invoke("join_channel_invite", { code: text });
        chState.profile = await invoke("get_profile");
        applySimpleMode(res.simpleMode);
        $("qr-sheet").hidden = true;
        await refreshChannels();
        await openChannel(res.channel.id);
        if (res.needsWizard && isAndroid) {
          openWizardSheet();
        }
      }
    } catch (e) {
      toast(errorText(e));
    }
  }

  $("qr-join-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    await processCodeInput($("qr-join-input").value);
  });

  function startQrScan() {
    if (androidBridge?.scanQr) {
      androidBridge.scanQr();
    } else {
      openQrSheet("join");
    }
  }

  $("ch-scan-btn")?.addEventListener("click", startQrScan);
  $("qr-scan-camera")?.addEventListener("click", startQrScan);

  window.handleChannelInviteCode = (text) => processCodeInput(text);
  window.onAndroidQrResult = (code) => processCodeInput(code);

  // -------------------------------------------------------------------------
  // Мастер разрешений Android (для телефона мамы)
  // -------------------------------------------------------------------------

  function refreshWizard() {
    if (!androidBridge?.getWizardPermissions) return;
    let status;
    try {
      status = JSON.parse(androidBridge.getWizardPermissions());
    } catch {
      return;
    }
    const updateStep = (key, ok) => {
      $(`wiz-step-${key}`)?.classList.toggle("done", Boolean(ok));
      $(`wiz-badge-${key}`).hidden = !ok;
      $(`wiz-btn-${key}`).hidden = Boolean(ok);
    };
    updateStep("notif", status.notifications);
    updateStep("media", status.mic && status.camera);
    updateStep("battery", status.battery);
    $("wiz-done-btn").hidden = !(status.notifications && status.mic && status.camera && status.battery);
  }

  function openWizardSheet() {
    refreshWizard();
    $("wizard-sheet").hidden = false;
  }

  $("wiz-close").addEventListener("click", () => ($("wizard-sheet").hidden = true));
  $("wiz-done-btn").addEventListener("click", () => ($("wizard-sheet").hidden = true));
  $("open-wizard-btn")?.addEventListener("click", () => {
    closeSettings();
    openWizardSheet();
  });

  $("wiz-btn-notif").addEventListener("click", () => androidBridge?.requestWizardStep?.("notif"));
  $("wiz-btn-media").addEventListener("click", () => androidBridge?.requestWizardStep?.("media"));
  $("wiz-btn-battery").addEventListener("click", () => androidBridge?.requestWizardStep?.("battery"));
  window.onAndroidPermissionsChanged = refreshWizard;

  // -------------------------------------------------------------------------
  // Настройки простого режима, фона и имени
  // -------------------------------------------------------------------------

  $("simple-mode-toggle")?.addEventListener("change", async () => {
    const simpleMode = $("simple-mode-toggle").checked;
    try {
      chState.profile = await invoke("update_profile", { simpleMode });
      applySimpleMode(simpleMode);
      renderChannelsList();
    } catch (e) {
      toast(errorText(e));
    }
  });

  $("bg-presence-toggle")?.addEventListener("change", async () => {
    const backgroundEnabled = $("bg-presence-toggle").checked;
    try {
      chState.profile = await invoke("update_profile", { backgroundEnabled });
      updatePresenceUi();
      syncAndroidPresence();
    } catch (e) {
      toast(errorText(e));
    }
  });

  window.onProfileNameChanged = (name) => {
    clearTimeout(chState.nameSyncTimer);
    chState.nameSyncTimer = setTimeout(() => {
      invoke("update_profile", { name: name.trim() })
        .then((p) => {
          chState.profile = p;
        })
        .catch(() => {});
    }, 400);
  };

  window.onChannelsBack = () => {
    if (!$("incoming-call-overlay").hidden) {
      return true;
    }
    if (!$("wizard-sheet").hidden) {
      $("wizard-sheet").hidden = true;
      return true;
    }
    if (!$("qr-sheet").hidden) {
      $("qr-sheet").hidden = true;
      return true;
    }
    if (!$("channel-view").hidden) {
      chState.activeChannelId = null;
      showView("connect");
      refreshChannels();
      return true;
    }
    return false;
  };

  window.onAndroidChannelAction = async (raw) => {
    let action = raw;
    if (typeof raw === "string") {
      try {
        action = JSON.parse(raw);
      } catch {
        return;
      }
    }
    if (!action) return;
    if (action.kind === "open_channel" && action.channelId) {
      await openChannel(action.channelId);
    } else if (action.kind === "answer_call" && action.channelId && action.callId) {
      await answerIncomingOrJoin(action.channelId, action.callId, Boolean(action.video));
    } else if (action.kind === "decline_call" && action.channelId && action.callId) {
      hideIncomingUi();
      await invoke("decline_channel_call", {
        channelId: action.channelId,
        callId: action.callId,
      }).catch(() => {});
    }
  };

  // -------------------------------------------------------------------------
  // События от Rust-менеджера каналов
  // -------------------------------------------------------------------------

  listen("channel-message", ({ payload: msg }) => {
    if (chState.activeChannelId === msg.channelId && !$("channel-view").hidden) {
      const list = chState.messages.get(msg.channelId) || [];
      if (!list.some((m) => m.id === msg.id)) {
        list.push(msg);
        chState.messages.set(msg.channelId, list);
        renderChannelMessages(true);
      }
      invoke("mark_channel_read", { channelId: msg.channelId }).catch(() => {});
    }
    refreshChannels();
  });

  listen("channel-ack", ({ payload }) => {
    const list = chState.messages.get(payload.channelId);
    if (!list) return;
    const set = new Set(payload.ids);
    let changed = false;
    for (const m of list) {
      if (set.has(m.id) && m.status !== "delivered") {
        m.status = "delivered";
        changed = true;
      }
    }
    if (changed && chState.activeChannelId === payload.channelId) {
      renderChannelMessages(false);
    }
  });

  listen("channel-synced", async ({ payload }) => {
    if (chState.activeChannelId === payload.channelId) {
      try {
        const msgs = await invoke("get_channel_messages", { channelId: payload.channelId });
        chState.messages.set(payload.channelId, msgs);
        renderChannelMessages(true);
      } catch {}
    }
    refreshChannels();
  });

  listen("channel-call-incoming", ({ payload }) => {
    refreshChannels();
    showIncomingCall(payload);
  });

  listen("channel-call-host-switch", async ({ payload }) => {
    if (!chState.activeCall || chState.activeCall.callId !== payload.callId) return;
    try {
      const { input, output } = formValues();
      const joined = await invoke("switch_channel_call_host", {
        channelId: payload.channelId,
        callId: payload.callId,
        hostInvite: payload.hostInvite,
        input,
        output,
      });
      await enterChannelCallRoom({
        callId: payload.callId,
        channelId: payload.channelId,
        channelName: chState.activeCall.channelName,
        video: chState.activeCall.video,
        hosting: false,
        joined,
      });
    } catch (e) {
      toast(`Не удалось переключить канал звонка: ${errorText(e)}`);
    }
  });

  listen("channel-call-answered-elsewhere", ({ payload }) => {
    if (chState.incomingCall?.callId === payload.callId) {
      hideIncomingUi();
    }
  });

  listen("channel-call-ended", ({ payload }) => {
    if (chState.incomingCall?.callId === payload.callId) {
      hideIncomingUi();
    }
    refreshChannels();
  });

  // -------------------------------------------------------------------------
  // Инициализация каналов
  // -------------------------------------------------------------------------

  async function initChannels() {
    try {
      chState.profile = await invoke("get_profile");
      const currentName = $("name").value.trim();
      if (currentName && !chState.profile.name) {
        chState.profile = await invoke("update_profile", { name: currentName });
      } else if (!currentName && chState.profile.name) {
        $("name").value = chState.profile.name;
        store.set("name", chState.profile.name);
        renderWho();
      }
      applySimpleMode(chState.profile.simpleMode);
      updatePresenceUi();
      selectHomeTab(chState.homeTab, false);
      await refreshChannels();
      if (androidBridge?.takeChannelAction) {
        const pending = androidBridge.takeChannelAction();
        if (pending) await window.onAndroidChannelAction(pending);
      }
    } catch (e) {
      console.warn("Ошибка запуска каналов", e);
    }
  }

  initChannels();
})();
