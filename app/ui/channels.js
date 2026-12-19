// Логика личных 1-на-1 чатов, встроенных звонков в стиле Telegram, простого режима и QR-приглашений.

(() => {
  const PIP_CORNERS = ["pos-br", "pos-bl", "pos-tr", "pos-tl"];
  const RING_TIMEOUT_MS = 90_000;
  const DELETE_ARM_MS = 4_000;

  const chState = {
    profile: null,
    channels: [],
    activeChannelId: null,
    messages: new Map(), // channelId -> StoredMessage[]
    drafts: new Map(), // channelId -> string
    homeTab: store.get("homeTab", "chats"),
    activeCall: null, // { callId, channelId, channelName, video, hosting, connectedAt, minimized, unread, peer, peerAvatar, muted, deafened, reconnecting, reconnectAttempt, camera, cameraId, cameraViewers }
    incomingCall: null, // ActiveChannelCall
    callBusy: false,
    callGen: 0,
    callTransitionOwner: 0,
    nextTransitionOwner: 1,
    glareSupersededGens: new Set(),
    finishingLocally: false,
    pendingEndCall: Promise.resolve(),
    openSeq: 0,
    qrGen: 0,
    qrChannelId: null,
    qrInviteCode: "",
    qrDeepLink: "",
    deviceSyncCode: "",
    deleteArmed: false,
    deleteArmTimer: null,
    ringTimer: null,
    ringTimeout: null,
    ringCtx: null,
    nameSyncTimer: null,
    callTimer: null,
    chromeHidden: false,
    pipCorner: PIP_CORNERS.includes(store.get("chPipCorner", "pos-br"))
      ? store.get("chPipCorner", "pos-br")
      : "pos-br",
    remoteFit: "cover",
    remoteView: null,
    remotePeerId: null,
    selfView: null,
    selfPeerId: null,
    optsGen: 0,
    wizShowFsi: false,
  };

  function isOnWifi() {
    if (!isAndroid || !androidBridge?.networkType) return true;
    return androidBridge.networkType() === "wifi";
  }

  function applySimpleMode(enabled) {
    document.documentElement.classList.toggle("simple-mode", Boolean(enabled));
    const toggle = $("simple-mode-toggle");
    if (toggle) toggle.checked = Boolean(enabled);
    if (enabled) selectHomeTab("chats", false);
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

  function formatDuration(ms) {
    const total = Math.max(0, Math.floor(ms / 1000));
    const h = Math.floor(total / 3600);
    const m = Math.floor((total % 3600) / 60);
    const s = total % 60;
    const mm = String(m).padStart(2, "0");
    const ss = String(s).padStart(2, "0");
    return h > 0 ? `${h}:${mm}:${ss}` : `${mm}:${ss}`;
  }

  function updatePresenceUi() {
    const enabled = chState.profile?.backgroundEnabled ?? true;
    $("presence-pill")?.classList.toggle("off", !enabled);
    const label = $("presence-text");
    if (label) label.textContent = enabled ? "На связи" : "Фон выключен";
    const bgToggle = $("bg-presence-toggle");
    if (bgToggle) bgToggle.checked = Boolean(enabled);
  }

  function currentChannel() {
    return chState.channels.find((c) => c.id === chState.activeChannelId) || null;
  }

  function mergeMessages(existing, incoming) {
    const byId = new Map();
    for (const msg of existing || []) {
      byId.set(msg.id, { ...msg });
    }
    for (const msg of incoming || []) {
      const prev = byId.get(msg.id);
      if (prev) {
        const status = prev.status === "delivered" || msg.status === "delivered" ? "delivered" : msg.status;
        byId.set(msg.id, { ...prev, ...msg, status });
      } else {
        byId.set(msg.id, { ...msg });
      }
    }
    return [...byId.values()].sort((a, b) => a.timeMs - b.timeMs || a.id - b.id);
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
      const isCurrentCall = chState.activeCall?.channelId === ch.id;
      const li = document.createElement("li");
      li.className = `channel-card${ch.activeCall || isCurrentCall ? " has-call" : ""}`;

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

      if (isCurrentCall) {
        const returnBtn = document.createElement("button");
        returnBtn.type = "button";
        returnBtn.className = "channel-call-join";
        returnBtn.prepend(icon(chState.activeCall.video ? "camera" : "phone"));
        returnBtn.append(document.createTextNode("Идёт звонок · Вернуться"));
        returnBtn.addEventListener("click", () => returnToActiveCall());
        li.append(returnBtn);
      } else if (ch.activeCall) {
        const joinBtn = document.createElement("button");
        joinBtn.type = "button";
        joinBtn.className = "channel-call-join";
        joinBtn.prepend(icon(ch.activeCall.video ? "camera" : "phone"));
        joinBtn.append(
          document.createTextNode(
            ch.activeCall.video ? "Идёт видеозвонок · Присоединиться" : "Идёт звонок · Присоединиться",
          ),
        );
        joinBtn.addEventListener("click", () =>
          answerIncomingOrJoin(ch.id, ch.activeCall.callId, ch.activeCall.video),
        );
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
        lock.append(icon("lock"), document.createTextNode("Личный чат · E2EE"));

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
      if (chState.activeChannelId) updateChannelHeaderCallBanner();
    } catch (e) {
      console.warn("Не удалось обновить список чатов", e);
    }
  }

  function updateChannelHeaderCallBanner() {
    const ch = currentChannel();
    const banner = $("ch-active-call");
    if (!banner) return;
    const isCurrentCall = Boolean(ch && chState.activeCall?.channelId === ch.id);
    banner.hidden = !ch?.activeCall || isCurrentCall;
  }

  function saveCurrentDraft() {
    const prevId = chState.activeChannelId;
    const input = $("ch-input");
    if (prevId && input) {
      chState.drafts.set(prevId, input.value);
    }
  }

  async function openChannel(channelId, opts = {}) {
    if (!channelId) return;
    const seq = ++chState.openSeq;
    if (chState.activeChannelId && chState.activeChannelId !== channelId) {
      saveCurrentDraft();
    }
    chState.activeChannelId = channelId;

    let ch = currentChannel();
    if (!ch) {
      await refreshChannels();
      if (seq !== chState.openSeq) return;
      ch = currentChannel();
      if (!ch) return;
    }

    paintAvatar($("ch-head-avatar"), ch.name, null);
    $("ch-head-title").textContent = ch.name;
    $("ch-head-sub").textContent = "Шифрование E2EE";
    const input = $("ch-input");
    if (input) input.value = chState.drafts.get(channelId) || "";

    if (chState.messages.has(channelId)) {
      renderChannelMessages(true);
    }
    showView("channel");

    if (chState.activeCall) {
      if (chState.activeCall.channelId !== channelId) {
        chState.activeCall.minimized = true;
      } else if (opts.expandCall) {
        chState.activeCall.minimized = false;
        chState.activeCall.unread = 0;
      }
      renderCallUi();
    }
    updateChannelHeaderCallBanner();

    try {
      const msgs = await invoke("get_channel_messages", { channelId });
      if (seq !== chState.openSeq) return;
      const merged = mergeMessages(chState.messages.get(channelId), msgs);
      chState.messages.set(channelId, merged);
      renderChannelMessages(true);

      const viewingCallStage =
        chState.activeCall?.channelId === channelId && !chState.activeCall.minimized;
      if (!viewingCallStage) {
        await invoke("mark_channel_read", { channelId });
        if (seq !== chState.openSeq) return;
        const target = chState.channels.find((c) => c.id === channelId);
        if (target) target.unread = 0;
        renderChannelsList();
      }
    } catch (e) {
      if (seq === chState.openSeq) toast(errorText(e));
    }
  }

  function buildMessageRow(m, myUserId, isSimple) {
    const isMine = m.senderId === myUserId;
    const row = document.createElement("div");
    row.className = `ch-msg-row${isMine ? " mine" : ""}`;
    row.dataset.msgId = String(m.id);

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
      const statusEl = document.createElement("span");
      statusEl.className = "ch-msg-status";
      statusEl.dataset.status = m.status === "delivered" ? "delivered" : "sent";
      statusEl.append(icon(m.status === "delivered" ? "checks" : "check"));
      meta.append(statusEl);
    }
    bubble.append(meta);
    row.append(bubble);
    return row;
  }

  function renderChannelMessages(scrollToBottom) {
    const box = $("ch-messages");
    if (!box) return;
    const channelId = chState.activeChannelId;
    const msgs = chState.messages.get(channelId) || [];
    const myUserId = chState.profile?.userId;
    const isSimple = Boolean(chState.profile?.simpleMode);

    box.innerHTML = "";
    box.dataset.channelId = channelId || "";
    for (const m of msgs) {
      box.append(buildMessageRow(m, myUserId, isSimple));
    }
    if (scrollToBottom) box.scrollTop = box.scrollHeight;
  }

  function appendChannelMessage(msg, forceScroll = false) {
    const box = $("ch-messages");
    if (!box || box.dataset.channelId !== msg.channelId) {
      renderChannelMessages(true);
      return;
    }
    const idStr = String(msg.id);
    for (const el of box.children) {
      if (el.dataset?.msgId === idStr) return;
    }

    const list = chState.messages.get(msg.channelId) || [];
    const last = list.length >= 2 ? list[list.length - 2] : null;
    if (last && (msg.timeMs < last.timeMs || (msg.timeMs === last.timeMs && msg.id < last.id))) {
      renderChannelMessages(forceScroll);
      return;
    }

    const nearBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 80;
    box.append(buildMessageRow(msg, chState.profile?.userId, Boolean(chState.profile?.simpleMode)));
    if (forceScroll || nearBottom) box.scrollTop = box.scrollHeight;
  }

  function patchMessageAcks(channelId, ids) {
    const box = $("ch-messages");
    if (!box || chState.activeChannelId !== channelId || box.dataset.channelId !== channelId) {
      return;
    }
    const targetIds = new Set(ids.map((id) => String(id)));
    for (const row of box.children) {
      if (!targetIds.has(row.dataset?.msgId)) continue;
      const statusEl = row.querySelector?.(".ch-msg-status");
      if (statusEl && statusEl.dataset?.status !== "delivered") {
        statusEl.dataset.status = "delivered";
        statusEl.replaceChildren(icon("checks"));
      }
    }
  }

  function leaveChannelView() {
    saveCurrentDraft();
    chState.activeChannelId = null;
    closeCallOptionsMenu();
    if (chState.activeCall) chState.activeCall.minimized = true;
    showView("connect");
    renderCallUi();
    refreshChannels();
  }

  $("ch-back-btn").addEventListener("click", leaveChannelView);

  $("ch-input").addEventListener("input", () => {
    if (chState.activeChannelId) {
      chState.drafts.set(chState.activeChannelId, $("ch-input").value);
    }
  });

  $("ch-input").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && !isAndroid && !e.isComposing) {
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
    chState.drafts.set(channelId, "");
    try {
      const msg = await invoke("send_channel_message", { channelId, text });
      const list = chState.messages.get(channelId) || [];
      if (!list.some((m) => m.id === msg.id)) {
        list.push(msg);
        list.sort((a, b) => a.timeMs - b.timeMs || a.id - b.id);
        chState.messages.set(channelId, list);
        if (chState.activeChannelId === channelId) appendChannelMessage(msg, true);
      }
      refreshChannels();
    } catch (err) {
      if (chState.activeChannelId === channelId) {
        const current = input.value;
        const restored = current ? `${text}\n${current}` : text;
        input.value = restored;
        chState.drafts.set(channelId, restored);
      } else {
        const prev = chState.drafts.get(channelId) || "";
        chState.drafts.set(channelId, prev ? `${text}\n${prev}` : text);
      }
      toast(errorText(err));
    }
  });

  // -------------------------------------------------------------------------
  // Встроенная сцена 1-на-1 звонка внутри #channel-view
  // -------------------------------------------------------------------------

  function stopRemoteView() {
    if (chState.remoteView) {
      chState.remoteView.stop();
      chState.remoteView = null;
    }
    chState.remotePeerId = null;
    const canvas = $("ch-call-remote-canvas");
    if (canvas) canvas.hidden = true;
    const fallback = $("ch-call-remote-fallback");
    if (fallback) fallback.hidden = false;
    const stage = $("ch-call-stage");
    if (stage) {
      stage.classList.remove("has-remote-video", "chrome-hidden");
    }
    chState.chromeHidden = false;
  }

  function stopSelfView() {
    if (chState.selfView) {
      chState.selfView.stop();
      chState.selfView = null;
    }
    chState.selfPeerId = null;
    const canvas = $("ch-call-self-canvas");
    if (canvas) canvas.hidden = true;
  }

  function stopAllCallViews() {
    stopRemoteView();
    stopSelfView();
  }

  function syncCallViews() {
    const active = chState.activeCall;
    const stageVisible = Boolean(
      active && !active.minimized && !document.hidden && chState.activeChannelId === active.channelId,
    );
    if (!stageVisible || active.reconnecting || !call.me) {
      stopRemoteView();
      if (!stageVisible || !call.me) stopSelfView();
      return;
    }

    const peer = active.peer;
    if (peer?.camera) {
      if (chState.remotePeerId !== peer.id || !chState.remoteView) {
        stopRemoteView();
        chState.remotePeerId = peer.id;
        chState.remoteView = createScreenView({
          peer: peer.id,
          canvas: $("ch-call-remote-canvas"),
          camera: { layer: 2 },
          onFrame: () => {
            if (!chState.activeCall || chState.remotePeerId !== peer.id) return;
            $("ch-call-remote-fallback").hidden = true;
            $("ch-call-stage").classList.add("has-remote-video");
          },
          onFail: () => {
            if (chState.remotePeerId === peer.id) stopRemoteView();
          },
        });
      }
    } else if (chState.remoteView) {
      stopRemoteView();
    }

    const myId = call.me?.id ?? null;
    if (active.camera && myId !== null) {
      if (chState.selfPeerId !== myId || !chState.selfView) {
        stopSelfView();
        chState.selfPeerId = myId;
        chState.selfView = createScreenView({
          peer: myId,
          canvas: $("ch-call-self-canvas"),
          camera: { layer: 0 },
          onFrame: () => {
            if (!chState.activeCall?.camera || chState.selfPeerId !== myId) return;
            $("ch-call-self-canvas").hidden = false;
          },
          onFail: () => {
            if (chState.selfPeerId === myId) stopSelfView();
          },
        });
      }
    } else if (chState.selfView) {
      stopSelfView();
    }
  }

  function callStatusText(active) {
    if (!active) return "";
    if (active.reconnecting) {
      return active.reconnectAttempt > 1
        ? `Связь восстанавливается… (${active.reconnectAttempt})`
        : "Связь восстанавливается…";
    }
    if (active.connectedAt) return formatDuration(Date.now() - active.connectedAt);
    return active.peer ? "Подключение…" : "Вызов…";
  }

  function startCallTimer() {
    clearInterval(chState.callTimer);
    chState.callTimer = setInterval(() => {
      if (!chState.activeCall) {
        stopCallTimer();
        return;
      }
      if (!document.hidden) renderCallTimers();
    }, 1000);
  }

  function stopCallTimer() {
    clearInterval(chState.callTimer);
    chState.callTimer = null;
  }

  function renderCallTimers() {
    const active = chState.activeCall;
    if (!active) return;
    const text = callStatusText(active);
    const timerEl = $("ch-call-timer");
    if (timerEl) timerEl.textContent = text;
    const statusEl = $("ch-call-status");
    if (statusEl) statusEl.textContent = text;
    const barLabel = $("ch-call-bar-label");
    if (barLabel) barLabel.textContent = `${active.channelName} · ${text}`;
    const homeLabel = $("home-active-call-label");
    if (homeLabel) homeLabel.textContent = `Идёт звонок · ${active.channelName} · ${text} · Вернуться`;
  }

  function routeLabel(route) {
    if (route === "speaker") return "Громкий";
    if (route === "earpiece") return "Ухо";
    return "Авто";
  }

  function updateUnreadBadges(active) {
    const count = active?.unread || 0;
    const text = count > 99 ? "99+" : String(count);
    for (const id of ["ch-call-unread", "ch-call-chat-unread"]) {
      const el = $(id);
      if (!el) continue;
      el.hidden = count === 0;
      el.textContent = text;
    }
  }

  function renderCallUi() {
    const active = chState.activeCall;
    const stage = $("ch-call-stage");
    const bar = $("ch-call-bar");
    const homeBar = $("home-active-call-bar");

    if (!active) {
      if (stage) stage.hidden = true;
      if (bar) bar.hidden = true;
      if (homeBar) homeBar.hidden = true;
      closeCallOptionsMenu();
      stopCallTimer();
      stopAllCallViews();
      updateChannelHeaderCallBanner();
      return;
    }

    const inSameChannel = chState.activeChannelId === active.channelId && !$("channel-view").hidden;
    const showStage = inSameChannel && !active.minimized;
    if (stage) {
      stage.hidden = !showStage;
      stage.classList.toggle("fit-contain", chState.remoteFit === "contain");
      stage.classList.toggle("chrome-hidden", showStage && chState.chromeHidden && stage.classList.contains("has-remote-video"));
    }
    if (bar) bar.hidden = showStage;
    if (homeBar) homeBar.hidden = false;

    const displayName = active.peer?.name || active.channelName;
    const titleEl = $("ch-call-title");
    if (titleEl) titleEl.textContent = displayName;
    const nameEl = $("ch-call-remote-name");
    if (nameEl) nameEl.textContent = displayName;
    const avatarEl = $("ch-call-avatar");
    if (avatarEl) paintAvatar(avatarEl, displayName, active.peerAvatar || null);

    const wrap = $("ch-call-avatar-wrap");
    if (wrap) {
      wrap.classList.toggle("ringing", !active.connectedAt && !active.reconnecting);
      wrap.classList.toggle("speaking", Boolean(active.peer?.speaking));
    }

    const pip = $("ch-call-self-pip");
    if (pip) {
      pip.hidden = !active.camera;
      for (const cls of PIP_CORNERS) pip.classList.toggle(cls, chState.pipCorner === cls);
    }
    const selfCanvas = $("ch-call-self-canvas");
    if (selfCanvas) {
      const mirror = !isAndroid || active.cameraId !== "back";
      selfCanvas.classList.toggle("mirrored", mirror);
    }

    const flipBtn = $("ch-call-flip");
    if (flipBtn) flipBtn.hidden = !isAndroid || !active.camera;

    const micBtn = $("ch-call-mic-btn");
    if (micBtn) {
      micBtn.classList.toggle("muted", Boolean(active.muted));
      micBtn.replaceChildren(icon("mic", Boolean(active.muted)));
      micBtn.setAttribute("aria-label", active.muted ? "Включить микрофон" : "Выключить микрофон");
    }

    const barMic = $("ch-call-bar-mic");
    if (barMic) {
      barMic.classList.toggle("muted", Boolean(active.muted));
      barMic.replaceChildren(icon("mic", Boolean(active.muted)));
      barMic.setAttribute("aria-label", active.muted ? "Включить микрофон" : "Выключить микрофон");
    }

    const camBtn = $("ch-call-cam-btn");
    if (camBtn) {
      camBtn.classList.toggle("active", Boolean(active.camera));
      camBtn.replaceChildren(icon("camera", !active.camera));
      camBtn.setAttribute("aria-label", active.camera ? "Выключить камеру" : "Включить камеру");
    }

    const audioBtn = $("ch-call-audio-btn");
    const audioLbl = $("ch-call-audio-label");
    if (audioBtn) {
      if (isAndroid) {
        const route = typeof audioRoute === "function" ? audioRoute() : "auto";
        audioBtn.classList.toggle("active", route === "speaker");
        audioBtn.classList.remove("muted");
        audioBtn.replaceChildren(icon(route === "earpiece" ? "phone" : "headphones"));
        audioBtn.setAttribute("aria-label", `Звук: ${routeLabel(route)}`);
        if (audioLbl) audioLbl.textContent = routeLabel(route);
      } else {
        audioBtn.classList.toggle("muted", Boolean(active.deafened));
        audioBtn.classList.remove("active");
        audioBtn.replaceChildren(icon(active.deafened ? "volume-off" : "headphones"));
        audioBtn.setAttribute("aria-label", active.deafened ? "Включить звук" : "Выключить звук");
        if (audioLbl) audioLbl.textContent = active.deafened ? "Без звука" : "Звук";
      }
    }

    updateUnreadBadges(active);
    renderCallTimers();
    updateChannelHeaderCallBanner();
    syncCallViews();
  }

  function minimizeDirectCall() {
    const active = chState.activeCall;
    if (!active) return;
    active.minimized = true;
    active.unread = 0;
    chState.chromeHidden = false;
    closeCallOptionsMenu();
    if (chState.activeChannelId !== active.channelId) {
      openChannel(active.channelId);
      return;
    }
    renderCallUi();
    invoke("mark_channel_read", { channelId: active.channelId }).catch(() => {});
    const target = chState.channels.find((c) => c.id === active.channelId);
    if (target) target.unread = 0;
    renderChannelsList();
    const box = $("ch-messages");
    if (box) box.scrollTop = box.scrollHeight;
  }

  function returnToActiveCall() {
    const active = chState.activeCall;
    if (!active) return;
    if (chState.activeChannelId !== active.channelId || $("channel-view").hidden) {
      openChannel(active.channelId, { expandCall: true });
    } else {
      active.minimized = false;
      active.unread = 0;
      renderCallUi();
    }
  }

  function closeCallOptionsMenu() {
    chState.optsGen++;
    const menu = $("ch-call-opts-menu");
    if (menu) menu.hidden = true;
    const btn = $("ch-call-opts-btn");
    if (btn) btn.setAttribute("aria-expanded", "false");
  }

  function fillOptSelect(select, items, currentValue, defaultLabel) {
    if (!select) return;
    select.innerHTML = "";
    if (defaultLabel !== null) {
      const def = document.createElement("option");
      def.value = "";
      def.textContent = defaultLabel;
      select.append(def);
    }
    for (const item of items) {
      const opt = document.createElement("option");
      opt.value = item.value;
      opt.textContent = item.label;
      select.append(opt);
    }
    select.value = currentValue || "";
  }

  async function toggleCallOptionsMenu(e) {
    e.stopPropagation();
    const menu = $("ch-call-opts-menu");
    if (!menu) return;
    if (!menu.hidden) {
      closeCallOptionsMenu();
      return;
    }
    const gen = ++chState.optsGen;
    menu.hidden = false;
    $("ch-call-opts-btn")?.setAttribute("aria-expanded", "true");

    const peer = window.DirectCallHost?.getPeer?.() || chState.activeCall?.peer;
    const volSlider = $("ch-opt-volume");
    const volOut = $("ch-opt-volume-val");
    if (volSlider && volOut) {
      let saved = 100;
      const all = store.get("volumes", null);
      if (peer && all && typeof all === "object" && Object.hasOwn(all, peer.name)) {
        saved = all[peer.name];
      }
      volSlider.value = String(saved);
      volSlider.disabled = !peer;
      volOut.textContent = `${saved}%`;
    }

    try {
      const [cams, devs] = await Promise.all([
        invoke("camera_sources").catch(() => []),
        invoke("list_devices").catch(() => null),
      ]);
      if (gen !== chState.optsGen || menu.hidden) return;
      fillOptSelect(
        $("ch-opt-camera"),
        (cams || []).map((c) => ({ value: c.id, label: c.name })),
        chState.activeCall?.cameraId || store.get("camera", ""),
        null,
      );
      if (devs) {
        fillOptSelect(
          $("ch-opt-input"),
          (devs.inputs || []).map((n) => ({ value: n, label: n })),
          store.get("input", ""),
          devs.defaultInput ? `По умолчанию (${devs.defaultInput})` : "По умолчанию",
        );
        fillOptSelect(
          $("ch-opt-output"),
          (devs.outputs || []).map((n) => ({ value: n, label: n })),
          store.get("output", ""),
          devs.defaultOutput ? `По умолчанию (${devs.defaultOutput})` : "По умолчанию",
        );
      }
    } catch {}
  }

  $("ch-call-minimize")?.addEventListener("click", minimizeDirectCall);
  $("ch-call-chat-btn")?.addEventListener("click", minimizeDirectCall);
  $("ch-call-bar-expand")?.addEventListener("click", returnToActiveCall);
  $("ch-call-bar")?.addEventListener("click", (e) => {
    if (e.target === $("ch-call-bar-mic") || e.target === $("ch-call-bar-end")) return;
    if (e.target?.closest?.("#ch-call-bar-mic, #ch-call-bar-end, #ch-call-bar-expand")) return;
    returnToActiveCall();
  });
  $("home-active-call-bar")?.addEventListener("click", returnToActiveCall);

  $("ch-call-mic-btn")?.addEventListener("click", () => window.DirectCallHost?.toggleMic?.());
  $("ch-call-bar-mic")?.addEventListener("click", (e) => {
    e.stopPropagation();
    window.DirectCallHost?.toggleMic?.();
  });
  $("ch-call-cam-btn")?.addEventListener("click", () => window.DirectCallHost?.toggleCamera?.());
  $("ch-call-flip")?.addEventListener("click", () => window.DirectCallHost?.flipCamera?.());
  $("ch-call-audio-btn")?.addEventListener("click", () => {
    if (isAndroid) {
      const order = ["auto", "speaker", "earpiece"];
      const cur = typeof audioRoute === "function" ? audioRoute() : "auto";
      const next = order[(order.indexOf(cur) + 1) % order.length];
      if (typeof setAudioRoute === "function") setAudioRoute(next);
      renderCallUi();
    } else {
      window.DirectCallHost?.toggleDeafen?.();
    }
  });
  $("ch-call-end-btn")?.addEventListener("click", () => {
    endActiveDirectCall({ sendEnd: true });
  });
  $("ch-call-bar-end")?.addEventListener("click", (e) => {
    e.stopPropagation();
    endActiveDirectCall({ sendEnd: true });
  });

  $("ch-call-self-pip")?.addEventListener("click", (e) => {
    e.stopPropagation();
    const idx = (PIP_CORNERS.indexOf(chState.pipCorner) + 1) % PIP_CORNERS.length;
    chState.pipCorner = PIP_CORNERS[idx];
    store.set("chPipCorner", chState.pipCorner);
    renderCallUi();
  });

  $("ch-call-remote")?.addEventListener("click", () => {
    if (!$("ch-call-opts-menu")?.hidden) {
      closeCallOptionsMenu();
      return;
    }
    if (!$("ch-call-stage")?.classList.contains("has-remote-video")) return;
    chState.chromeHidden = !chState.chromeHidden;
    renderCallUi();
  });
  $("ch-call-remote")?.addEventListener("dblclick", () => {
    if (!$("ch-call-stage")?.classList.contains("has-remote-video")) return;
    chState.remoteFit = chState.remoteFit === "cover" ? "contain" : "cover";
    renderCallUi();
  });

  $("ch-call-opts-btn")?.addEventListener("click", toggleCallOptionsMenu);
  $("ch-call-opts-menu")?.addEventListener("click", (e) => e.stopPropagation());
  $("ch-opt-camera")?.addEventListener("change", () => {
    const id = $("ch-opt-camera").value;
    store.set("camera", id);
    if (chState.activeCall?.camera && typeof startCamera === "function") {
      startCamera(id, true);
    }
  });
  $("ch-opt-input")?.addEventListener("change", () => {
    if (typeof chooseDevice === "function") chooseDevice("input", $("ch-opt-input").value);
  });
  $("ch-opt-output")?.addEventListener("change", () => {
    if (typeof chooseDevice === "function") chooseDevice("output", $("ch-opt-output").value);
  });
  $("ch-opt-volume")?.addEventListener("input", () => {
    const peer = window.DirectCallHost?.getPeer?.() || chState.activeCall?.peer;
    const val = Number($("ch-opt-volume").value);
    const out = $("ch-opt-volume-val");
    if (out) out.textContent = `${val}%`;
    if (peer) window.DirectCallHost?.setPeerVolume?.(peer.id, val);
  });

  // -------------------------------------------------------------------------
  // Переходы, сериализация, PTT, glare и события DirectCallHost
  // -------------------------------------------------------------------------

  async function prepareCallAudio(route) {
    if (typeof stopMicTest === "function") {
      await stopMicTest(false);
    }
    androidBridge?.prepareCall?.(route);
  }

  async function teardownGamingRoomIfActive() {
    if (call.me && call.mode !== "direct") {
      const wasHosting = Boolean(call.hosting);
      await invoke("disconnect").catch(() => {});
      if (wasHosting) await invoke("stop_server").catch(() => {});
      leaveRoom(null);
    }
  }

  async function enterDirectCall(
    started,
    { minimized = false, expectedGen = chState.callGen, preserveState = null } = {},
  ) {
    if (chState.callGen !== expectedGen) return;
    const remotePeer = (started.joined?.peers || []).find((p) => p.id !== started.joined?.me?.id) || null;
    const effectiveVideo = preserveState ? Boolean(preserveState.camera) : Boolean(started.video);
    chState.activeCall = {
      callId: started.callId,
      channelId: started.channelId,
      channelName: started.channelName,
      video: Boolean(started.video),
      hosting: Boolean(started.hosting),
      connectedAt: preserveState?.connectedAt ?? (remotePeer ? Date.now() : null),
      minimized: preserveState ? Boolean(preserveState.minimized) : Boolean(minimized),
      unread: preserveState ? preserveState.unread || 0 : 0,
      peer: remotePeer || preserveState?.peer || null,
      peerAvatar: preserveState?.peerAvatar ?? null,
      muted: preserveState
        ? Boolean(preserveState.muted)
        : Boolean(started.joined?.me?.muted),
      deafened: preserveState
        ? Boolean(preserveState.deafened)
        : Boolean(started.joined?.me?.deafened),
      reconnecting: false,
      reconnectAttempt: 0,
      camera: preserveState ? Boolean(preserveState.camera) : false,
      cameraId: preserveState?.cameraId || store.get("camera", isAndroid ? "front" : ""),
      cameraViewers: preserveState ? preserveState.cameraViewers || 0 : 0,
    };

    if (!preserveState) {
      if (chState.activeChannelId !== started.channelId || $("channel-view").hidden) {
        // Открываем экран чата сразу, не задерживая запуск звонка ожиданием refreshChannels/get_channel_messages.
        openChannel(started.channelId, { expandCall: !minimized });
      }
      if (chState.callGen !== expectedGen || chState.activeCall?.callId !== started.callId) return;
      chState.activeChannelId = started.channelId;
      showView("channel");
    }
    renderCallUi();
    startCallTimer();
    renderChannelsList();

    try {
      await window.DirectCallHost.start(started.joined, {
        channelId: started.channelId,
        channelName: started.channelName,
        video: effectiveVideo,
        hosting: Boolean(started.hosting),
      });
    } catch (e) {
      if (chState.callGen === expectedGen && chState.activeCall?.callId === started.callId) {
        await endActiveDirectCall({ sendEnd: true });
      }
      throw e;
    }

    if (chState.callGen !== expectedGen || chState.activeCall?.callId !== started.callId) return;
    const livePeer = window.DirectCallHost.getPeer?.();
    if (livePeer) {
      chState.activeCall.peer = livePeer;
      if (!chState.activeCall.connectedAt) chState.activeCall.connectedAt = Date.now();
    }
    renderCallUi();
  }

  async function endActiveDirectCall({ sendEnd = true, toastMsg = null } = {}) {
    const active = chState.activeCall;
    const wasHosting = Boolean(active?.hosting || call.hosting);
    const endGen = ++chState.callGen;
    chState.activeCall = null;
    stopCallTimer();
    stopAllCallViews();
    closeCallOptionsMenu();

    chState.finishingLocally = true;
    try {
      window.DirectCallHost?.finish?.(null);
    } finally {
      chState.finishingLocally = false;
    }

    renderCallUi();
    renderChannelsList();
    if (toastMsg) toast(toastMsg);

    if (active && sendEnd) {
      const p = invoke("end_channel_call", {
        channelId: active.channelId,
        callId: active.callId,
      }).catch(() => {});
      chState.pendingEndCall = p;
      await p;
      refreshChannels();
    } else if (active && !sendEnd) {
      const p = (async () => {
        await invoke("disconnect").catch(() => {});
        if (wasHosting) await invoke("stop_server").catch(() => {});
      })();
      chState.pendingEndCall = p;
      await p;
      refreshChannels();
    }
    return endGen;
  }

  function handleDirectCallEnded(reason, channelId) {
    if (chState.finishingLocally) return;
    const active = chState.activeCall;
    if (!active || (channelId && active.channelId !== channelId)) return;
    chState.callGen++;
    chState.activeCall = null;
    stopCallTimer();
    stopAllCallViews();
    closeCallOptionsMenu();
    renderCallUi();
    renderChannelsList();

    const p = invoke("end_channel_call", {
      channelId: active.channelId,
      callId: active.callId,
    }).catch(() => {});
    chState.pendingEndCall = p;
    p.finally(() => refreshChannels());
  }

  window.onDirectCallUpdate = (event) => {
    if (!event) return;
    if (event.type === "ended") {
      handleDirectCallEnded(event.reason, event.channelId);
      return;
    }
    const active = chState.activeCall;
    if (!active) return;

    switch (event.type) {
      case "peer-joined":
        active.peer = event.peer;
        if (!active.connectedAt) active.connectedAt = Date.now();
        renderCallUi();
        break;
      case "peer-updated":
        if (event.isMe) {
          active.muted = Boolean(event.peer?.muted);
          active.deafened = Boolean(event.peer?.deafened);
        } else {
          active.peer = event.peer;
        }
        renderCallUi();
        break;
      case "peer-left":
        if (!active.peer || active.peer.id === event.peerId) {
          active.peer = null;
          active.peerAvatar = null;
          stopRemoteView();
          renderCallUi();
        }
        break;
      case "peer-avatar":
        if (active.peer && event.id === active.peer.id) {
          active.peerAvatar = event.url || null;
          paintAvatar($("ch-call-avatar"), active.peer.name || active.channelName, active.peerAvatar);
        }
        break;
      case "local-status":
        active.muted = Boolean(event.muted);
        active.deafened = Boolean(event.deafened);
        renderCallUi();
        break;
      case "reconnecting":
        active.reconnecting = true;
        active.reconnectAttempt = event.attempt || 1;
        stopRemoteView();
        renderCallUi();
        break;
      case "reconnected":
        active.reconnecting = false;
        active.reconnectAttempt = 0;
        active.peer = event.peer || null;
        if (event.me) {
          active.muted = Boolean(event.me.muted);
          active.deafened = Boolean(event.me.deafened);
        }
        renderCallUi();
        break;
      case "camera-changed":
        active.camera = Boolean(event.camera);
        active.cameraId = event.cameraId || active.cameraId;
        active.cameraViewers = event.cameraViewers || 0;
        renderCallUi();
        break;
    }
  };

  async function startChannelCall(channelId, video) {
    if (!channelId || chState.callBusy) return;
    const myOwner = chState.nextTransitionOwner++;
    chState.callTransitionOwner = myOwner;
    chState.callBusy = true;
    let gen = ++chState.callGen;
    let startedCallId = null;
    try {
      if (chState.incomingCall?.channelId === channelId) hideIncomingUi();
      if (chState.activeCall) {
        gen = await endActiveDirectCall({ sendEnd: true });
      } else {
        await chState.pendingEndCall;
      }
      if (gen !== chState.callGen) return;
      await teardownGamingRoomIfActive();
      if (gen !== chState.callGen) return;

      const route = video && isAndroid ? "speaker" : audioRoute();
      await prepareCallAudio(route);
      if (gen !== chState.callGen) return;

      const { input, output } = formValues();
      const started = await invoke("start_channel_call", {
        channelId,
        video: Boolean(video),
        onWifi: isOnWifi(),
        input,
        output,
      });
      if (gen !== chState.callGen) {
        // Не вызываем end_channel_call, если звонок заменён glare-оффером:
        // answer_channel_call сам вызывает shutdown() для прежнего сервера.
        if (chState.glareSupersededGens.has(gen)) {
          chState.glareSupersededGens.delete(gen);
        } else {
          await invoke("end_channel_call", {
            channelId: started.channelId,
            callId: started.callId,
          }).catch(() => {});
        }
        return;
      }
      startedCallId = started.callId;
      await enterDirectCall(started, { minimized: false, expectedGen: gen });
    } catch (e) {
      if (gen !== chState.callGen) chState.glareSupersededGens.delete(gen);
      const stillMine = chState.callTransitionOwner === myOwner;
      const cancelledByOtherCall =
        !stillMine ||
        (startedCallId !== null && chState.activeCall && chState.activeCall.callId !== startedCallId);
      if (!cancelledByOtherCall) {
        if (!chState.activeCall) androidBridge?.callEnded?.();
        toast(`Не удалось позвонить: ${errorText(e)}`);
      }
    } finally {
      if (chState.callTransitionOwner === myOwner) {
        chState.callTransitionOwner = 0;
        chState.callBusy = false;
      }
    }
  }

  async function answerIncomingOrJoin(channelId, callId, video, { fromGlare = false } = {}) {
    if (!channelId || !callId) return;
    if (chState.callBusy && !fromGlare) return;

    const prevGen = chState.callGen;
    if (fromGlare && chState.callBusy) chState.glareSupersededGens.add(prevGen);
    const myOwner = chState.nextTransitionOwner++;
    chState.callTransitionOwner = myOwner;
    chState.callBusy = true;
    let gen = ++chState.callGen;
    let startedCallId = null;

    try {
      hideIncomingUi();
      if (chState.activeCall) {
        gen = await endActiveDirectCall({ sendEnd: !fromGlare });
      } else {
        await chState.pendingEndCall;
      }
      if (gen !== chState.callGen) return;
      await teardownGamingRoomIfActive();
      if (gen !== chState.callGen) return;

      const route = video && isAndroid ? "speaker" : audioRoute();
      await prepareCallAudio(route);
      if (gen !== chState.callGen) return;

      const { input, output } = formValues();
      const started = await invoke("answer_channel_call", {
        channelId,
        callId,
        video: Boolean(video),
        onWifi: isOnWifi(),
        input,
        output,
      });
      if (gen !== chState.callGen) {
        await invoke("end_channel_call", {
          channelId: started.channelId,
          callId: started.callId,
        }).catch(() => {});
        return;
      }
      startedCallId = started.callId;
      await enterDirectCall(started, { minimized: false, expectedGen: gen });
    } catch (e) {
      const stillMine = chState.callTransitionOwner === myOwner;
      const cancelledByOtherCall =
        !stillMine ||
        (startedCallId !== null && chState.activeCall && chState.activeCall.callId !== startedCallId);
      if (!cancelledByOtherCall) {
        if (!chState.activeCall) androidBridge?.callEnded?.();
        toast(`Не удалось ответить: ${errorText(e)}`);
      }
    } finally {
      if (chState.callTransitionOwner === myOwner) {
        chState.callTransitionOwner = 0;
        chState.callBusy = false;
      }
    }
  }

  $("ch-audio-btn").addEventListener("click", () => startChannelCall(chState.activeChannelId, false));
  $("ch-video-btn").addEventListener("click", () => startChannelCall(chState.activeChannelId, true));
  $("ch-join-call-btn").addEventListener("click", () => {
    const ch = currentChannel();
    if (ch?.activeCall) answerIncomingOrJoin(ch.id, ch.activeCall.callId, ch.activeCall.video);
  });

  // -------------------------------------------------------------------------
  // Входящие звонки (оверлей, баннер в комнате и баннер второго звонка)
  // -------------------------------------------------------------------------

  function startRingtone(ringCallId) {
    stopRingtone();
    chState.ringTimeout = setTimeout(() => {
      if (chState.incomingCall?.callId === ringCallId) hideIncomingUi();
    }, RING_TIMEOUT_MS);
    try {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (!Ctx) return;
      const ctx = new Ctx();
      chState.ringCtx = ctx;
      const beep = () => {
        if (!chState.incomingCall || chState.ringCtx !== ctx) return;
        if (ctx.state !== "running") {
          ctx.resume?.().catch(() => {});
          return;
        }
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
    clearTimeout(chState.ringTimeout);
    chState.ringTimeout = null;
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
    $("ch-waiting-banner").hidden = true;
    androidBridge?.dismissIncomingCall?.();
  }

  function showIncomingCall(offer) {
    if (
      chState.activeCall &&
      chState.activeCall.channelId === offer.channelId &&
      chState.activeCall.callId === offer.callId
    ) {
      return;
    }
    chState.incomingCall = offer;

    if (chState.activeCall) {
      // Второй входящий 1-на-1 звонок во время текущего разговора — тихий баннер.
      $("ch-waiting-title").textContent = `Входящий звонок от ${offer.callerName}${offer.video ? " (видео)" : ""}`;
      $("ch-waiting-banner").hidden = false;
      return;
    }
    if (call.me) {
      $("gaming-call-title").textContent = `Звонит ${offer.callerName}${offer.video ? " (видео)" : ""}`;
      $("gaming-call-sub").textContent = "Ответить и выйти из игровой комнаты?";
      $("gaming-call-banner").hidden = false;
      return;
    }

    const incIcon = $("inc-icon");
    if (incIcon) incIcon.replaceChildren(icon(offer.video ? "camera" : "phone"));
    $("inc-kind").textContent = offer.video ? "Входящий видеозвонок" : "Входящий звонок";
    $("inc-name").textContent = offer.callerName;
    paintAvatar($("inc-avatar"), offer.callerName, null);
    $("inc-sub").textContent = offer.video
      ? "При ответе сразу включатся камера и микрофон"
      : "Голосовой звонок";
    $("incoming-call-overlay").hidden = false;
    startRingtone(offer.callId);
  }

  $("inc-answer").addEventListener("click", () => {
    if (!chState.incomingCall) return;
    const { channelId, callId, video } = chState.incomingCall;
    answerIncomingOrJoin(channelId, callId, video);
  });
  $("inc-decline").addEventListener("click", async () => {
    const offer = chState.incomingCall;
    hideIncomingUi();
    if (offer) {
      await invoke("decline_channel_call", {
        channelId: offer.channelId,
        callId: offer.callId,
      }).catch(() => {});
    }
  });

  $("gaming-call-answer").addEventListener("click", () => {
    if (!chState.incomingCall) return;
    const { channelId, callId, video } = chState.incomingCall;
    answerIncomingOrJoin(channelId, callId, video);
  });
  $("gaming-call-decline").addEventListener("click", () => hideIncomingUi());

  $("ch-waiting-answer")?.addEventListener("click", () => {
    if (!chState.incomingCall) return;
    const { channelId, callId, video } = chState.incomingCall;
    answerIncomingOrJoin(channelId, callId, video);
  });
  $("ch-waiting-decline")?.addEventListener("click", async () => {
    const offer = chState.incomingCall;
    hideIncomingUi();
    if (offer) {
      await invoke("decline_channel_call", {
        channelId: offer.channelId,
        callId: offer.callId,
      }).catch(() => {});
    }
  });

  // -------------------------------------------------------------------------
  // QR-приглашения, перенос устройства и удаление чата
  // -------------------------------------------------------------------------

  function renderSvgInto(el, svgMarkup) {
    if (!el || !svgMarkup) return false;
    const parser = new DOMParser();
    const doc = parser.parseFromString(svgMarkup, "image/svg+xml");
    const svg = doc.documentElement;
    if (!svg || svg.tagName?.toLowerCase() !== "svg") return false;
    el.replaceChildren(document.importNode(svg, true));
    return true;
  }

  function disarmDelete() {
    clearTimeout(chState.deleteArmTimer);
    chState.deleteArmTimer = null;
    chState.deleteArmed = false;
    const btn = $("qr-delete-channel");
    if (btn) {
      btn.classList.remove("armed");
      btn.textContent = "Удалить";
    }
  }

  function closeQrSheet() {
    chState.qrGen++;
    disarmDelete();
    $("qr-sheet").hidden = true;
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
    const gen = ++chState.qrGen;
    const box = $("qr-device-box");
    const copyBtn = $("qr-device-copy");
    chState.deviceSyncCode = "";
    if (copyBtn) copyBtn.disabled = true;
    if (box) box.replaceChildren();
    try {
      const res = await invoke("device_sync_invite");
      if (gen !== chState.qrGen || $("qr-sheet").hidden) return;
      chState.deviceSyncCode = res.code || "";
      if (copyBtn) copyBtn.disabled = !chState.deviceSyncCode;
      if (!res.qrSvg || !renderSvgInto(box, res.qrSvg)) {
        const hint = document.createElement("p");
        hint.className = "qr-fallback-hint";
        hint.textContent = "Слишком много чатов для QR-кода — скопируйте код переноса кнопкой ниже.";
        box?.replaceChildren(hint);
      }
    } catch (e) {
      if (gen === chState.qrGen) toast(errorText(e));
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
    disarmDelete();
  }

  function openQrSheet(tab = "create", existingChannelId = null) {
    const gen = ++chState.qrGen;
    disarmDelete();
    chState.qrChannelId = existingChannelId;
    $("qr-create-form").hidden = Boolean(existingChannelId);
    $("qr-result").hidden = true;
    $("qr-mode-tabs").hidden = Boolean(existingChannelId);
    $("qr-title").textContent = existingChannelId ? "Пригласить в чат" : "Новый чат и QR";
    const joinInput = $("qr-join-input");
    if (joinInput) joinInput.value = "";
    $("qr-sheet").hidden = false;
    selectQrTab(tab);

    if (existingChannelId) {
      const simple = $("qr-existing-simple").checked;
      invoke("channel_invite", { channelId: existingChannelId, simple })
        .then((res) => {
          if (gen === chState.qrGen && !$("qr-sheet").hidden) showQrResult(res, true);
        })
        .catch((e) => {
          if (gen === chState.qrGen) toast(errorText(e));
        });
    } else {
      $("qr-ch-name").value = "";
    }
  }

  $("qr-close").addEventListener("click", closeQrSheet);
  $("qr-sheet").addEventListener("click", (e) => {
    if (e.target === $("qr-sheet")) closeQrSheet();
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
    const gen = ++chState.qrGen;
    invoke("channel_invite", {
      channelId: chState.qrChannelId,
      simple: $("qr-existing-simple").checked,
    })
      .then((res) => {
        if (gen === chState.qrGen && !$("qr-sheet").hidden) showQrResult(res, true);
      })
      .catch((e) => {
        if (gen === chState.qrGen) toast(errorText(e));
      });
  });

  $("qr-create-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const name = $("qr-ch-name").value.trim();
    const simpleMode = $("qr-ch-simple").checked;
    try {
      const res = await invoke("create_channel", { name, simpleMode });
      await refreshChannels();
      syncAndroidPresence();
      if (!$("qr-sheet").hidden) showQrResult(res, false);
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
    if (!chState.deviceSyncCode) return;
    try {
      await navigator.clipboard.writeText(chState.deviceSyncCode);
      toast("Код переноса скопирован");
    } catch {
      toast("Не удалось скопировать");
    }
  });

  $("qr-delete-channel").addEventListener("click", async () => {
    if (!chState.qrChannelId) return;
    if (!chState.deleteArmed) {
      chState.deleteArmed = true;
      const btn = $("qr-delete-channel");
      btn.classList.add("armed");
      btn.textContent = "Точно удалить?";
      clearTimeout(chState.deleteArmTimer);
      chState.deleteArmTimer = setTimeout(disarmDelete, DELETE_ARM_MS);
      return;
    }
    const id = chState.qrChannelId;
    disarmDelete();
    try {
      if (chState.activeCall?.channelId === id) {
        await endActiveDirectCall({ sendEnd: true });
      }
      await invoke("delete_channel", { channelId: id });
      closeQrSheet();
      chState.messages.delete(id);
      chState.drafts.delete(id);
      if (chState.activeChannelId === id) {
        chState.activeChannelId = null;
        showView("connect");
      }
      await refreshChannels();
      syncAndroidPresence();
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
        $("qr-join-input").value = "";
        closeQrSheet();
        await refreshChannels();
        syncAndroidPresence();
        toast(`Профиль перенесён · добавлено чатов: ${res.addedChannels}`);
      } else {
        const res = await invoke("join_channel_invite", { code: text });
        chState.profile = await invoke("get_profile");
        applySimpleMode(res.simpleMode);
        $("qr-join-input").value = "";
        closeQrSheet();
        await refreshChannels();
        syncAndroidPresence();
        await openChannel(res.channel.id);
        if (res.needsWizard && isAndroid) openWizardSheet();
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
    if (androidBridge?.scanQr) androidBridge.scanQr();
    else openQrSheet("join");
  }

  $("ch-scan-btn")?.addEventListener("click", startQrScan);
  $("qr-scan-camera")?.addEventListener("click", startQrScan);

  window.handleChannelInviteCode = (text) => processCodeInput(text);
  window.onAndroidQrResult = (code) => processCodeInput(code);

  // -------------------------------------------------------------------------
  // Мастер разрешений Android
  // -------------------------------------------------------------------------

  function refreshWizard() {
    if ($("wizard-sheet").hidden || !androidBridge?.getWizardPermissions) return;
    let status;
    try {
      status = JSON.parse(androidBridge.getWizardPermissions());
    } catch {
      return;
    }
    const updateStep = (key, ok) => {
      $(`wiz-step-${key}`)?.classList.toggle("done", Boolean(ok));
      const badge = $(`wiz-badge-${key}`);
      if (badge) badge.hidden = !ok;
      const btn = $(`wiz-btn-${key}`);
      if (btn) btn.hidden = Boolean(ok);
    };
    const fsiOk = status.fullScreenIntent !== false;
    if (status.fullScreenIntent === false) chState.wizShowFsi = true;
    const fsiStep = $("wiz-step-fsi");
    if (fsiStep) fsiStep.hidden = !chState.wizShowFsi;

    updateStep("notif", status.notifications);
    updateStep("media", status.mic && status.camera);
    updateStep("battery", status.battery);
    updateStep("fsi", fsiOk);
    $("wiz-done-btn").hidden = !(
      status.notifications &&
      status.mic &&
      status.camera &&
      status.battery &&
      fsiOk
    );
  }

  function openWizardSheet() {
    chState.wizShowFsi = false;
    $("wizard-sheet").hidden = false;
    refreshWizard();
  }

  function closeWizardSheet() {
    $("wizard-sheet").hidden = true;
  }

  $("wiz-close").addEventListener("click", closeWizardSheet);
  $("wiz-done-btn").addEventListener("click", closeWizardSheet);
  $("wizard-sheet").addEventListener("click", (e) => {
    if (e.target === $("wizard-sheet")) closeWizardSheet();
  });
  $("open-wizard-btn")?.addEventListener("click", () => {
    closeSettings();
    openWizardSheet();
  });

  $("wiz-btn-notif").addEventListener("click", () => androidBridge?.requestWizardStep?.("notif"));
  $("wiz-btn-media").addEventListener("click", () => androidBridge?.requestWizardStep?.("media"));
  $("wiz-btn-battery").addEventListener("click", () => androidBridge?.requestWizardStep?.("battery"));
  $("wiz-btn-fsi")?.addEventListener("click", () => androidBridge?.requestWizardStep?.("fsi"));
  window.onAndroidPermissionsChanged = refreshWizard;

  // -------------------------------------------------------------------------
  // Настройки простого режима, фона, имени и клавиатурные/системные события
  // -------------------------------------------------------------------------

  $("simple-mode-toggle")?.addEventListener("change", async () => {
    const toggle = $("simple-mode-toggle");
    const simpleMode = toggle.checked;
    try {
      chState.profile = await invoke("update_profile", { simpleMode });
      applySimpleMode(simpleMode);
      renderChannelsList();
    } catch (e) {
      toggle.checked = !simpleMode;
      toast(errorText(e));
    }
  });

  $("bg-presence-toggle")?.addEventListener("change", async () => {
    const toggle = $("bg-presence-toggle");
    const backgroundEnabled = toggle.checked;
    try {
      chState.profile = await invoke("update_profile", { backgroundEnabled });
      updatePresenceUi();
      syncAndroidPresence();
    } catch (e) {
      toggle.checked = !backgroundEnabled;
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

  document.addEventListener("click", () => {
    if (!$("ch-call-opts-menu")?.hidden) closeCallOptionsMenu();
  });

  document.addEventListener("keydown", (e) => {
    if (e.key !== "Escape") return;
    if (!$("ch-call-opts-menu")?.hidden) {
      closeCallOptionsMenu();
    } else if (!$("qr-sheet").hidden) {
      closeQrSheet();
    } else if (!$("wizard-sheet").hidden) {
      closeWizardSheet();
    }
  });

  document.addEventListener("visibilitychange", () => {
    if (document.hidden) {
      stopAllCallViews();
    } else if (chState.activeCall) {
      renderCallTimers();
      syncCallViews();
    }
  });

  window.onChannelsBack = () => {
    if (!$("incoming-call-overlay").hidden) return true;
    if (!$("wizard-sheet").hidden) {
      closeWizardSheet();
      return true;
    }
    if (!$("qr-sheet").hidden) {
      closeQrSheet();
      return true;
    }
    if (!$("ch-call-opts-menu")?.hidden) {
      closeCallOptionsMenu();
      return true;
    }
    if (!$("channel-view").hidden && chState.activeCall && !chState.activeCall.minimized) {
      minimizeDirectCall();
      return true;
    }
    if (!$("channel-view").hidden) {
      leaveChannelView();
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
    const existing = chState.messages.get(msg.channelId);
    const isDup = Boolean(existing?.some((m) => m.id === msg.id));
    if (!isDup) {
      if (existing) {
        existing.push(msg);
        existing.sort((a, b) => a.timeMs - b.timeMs || a.id - b.id);
      } else if (chState.activeChannelId === msg.channelId) {
        chState.messages.set(msg.channelId, [msg]);
      }
      if (chState.activeChannelId === msg.channelId && !$("channel-view").hidden) {
        appendChannelMessage(msg, false);
        const callCovering =
          chState.activeCall?.channelId === msg.channelId && !chState.activeCall.minimized;
        if (callCovering && msg.senderId !== chState.profile?.userId) {
          chState.activeCall.unread = (chState.activeCall.unread || 0) + 1;
          updateUnreadBadges(chState.activeCall);
        } else {
          invoke("mark_channel_read", { channelId: msg.channelId }).catch(() => {});
        }
      }
    }
    refreshChannels();
  });

  listen("channel-ack", ({ payload }) => {
    const list = chState.messages.get(payload.channelId);
    if (!list) return;
    const set = new Set(payload.ids);
    const changedIds = [];
    for (const m of list) {
      if (set.has(m.id) && m.status !== "delivered") {
        m.status = "delivered";
        changedIds.push(m.id);
      }
    }
    if (changedIds.length > 0) patchMessageAcks(payload.channelId, changedIds);
  });

  listen("channel-synced", async ({ payload }) => {
    if (chState.activeChannelId === payload.channelId) {
      const seq = chState.openSeq;
      try {
        const msgs = await invoke("get_channel_messages", { channelId: payload.channelId });
        if (seq === chState.openSeq && chState.activeChannelId === payload.channelId) {
          chState.messages.set(payload.channelId, mergeMessages(chState.messages.get(payload.channelId), msgs));
          renderChannelMessages(true);
        }
      } catch {}
    }
    refreshChannels();
  });

  listen("channel-call-incoming", ({ payload }) => {
    refreshChannels();
    showIncomingCall(payload);
  });

  listen("channel-call-glare-join", ({ payload }) => {
    answerIncomingOrJoin(payload.channelId, payload.callId, Boolean(payload.video), {
      fromGlare: true,
    });
  });

  listen("channel-call-host-switch", async ({ payload }) => {
    const snap = chState.activeCall;
    if (!snap || snap.callId !== payload.callId || snap.channelId !== payload.channelId) return;
    const switchGen = chState.callGen;
    const { channelId, callId, channelName, video } = snap;
    try {
      const { input, output } = formValues();
      const joined = await invoke("switch_channel_call_host", {
        channelId,
        callId,
        hostInvite: payload.hostInvite,
        input,
        output,
      });
      const prev = chState.activeCall;
      if (
        chState.callGen !== switchGen ||
        !prev ||
        prev.callId !== callId ||
        prev.channelId !== channelId
      ) {
        await invoke("disconnect").catch(() => {});
        return;
      }
      const preserveState = {
        connectedAt: prev.connectedAt,
        minimized: prev.minimized,
        unread: prev.unread,
        peer: prev.peer,
        peerAvatar: prev.peerAvatar,
        muted: prev.muted,
        deafened: prev.deafened,
        camera: prev.camera,
        cameraId: prev.cameraId,
        cameraViewers: prev.cameraViewers,
      };
      await enterDirectCall(
        { callId, channelId, channelName, video, hosting: false, joined },
        { minimized: prev.minimized, expectedGen: switchGen, preserveState },
      );
    } catch (e) {
      if (
        chState.callGen !== switchGen ||
        !chState.activeCall ||
        chState.activeCall.callId !== callId
      ) {
        return;
      }
      await endActiveDirectCall({
        sendEnd: false,
        toastMsg: `Не удалось переключить канал звонка: ${errorText(e)}`,
      });
    }
  });

  listen("channel-call-answered-elsewhere", ({ payload }) => {
    if (chState.incomingCall?.callId === payload.callId) hideIncomingUi();
  });

  listen("channel-call-ended", ({ payload }) => {
    if (chState.incomingCall?.callId === payload.callId) hideIncomingUi();
    if (
      chState.activeCall &&
      chState.activeCall.channelId === payload.channelId &&
      chState.activeCall.callId === payload.callId
    ) {
      endActiveDirectCall({ sendEnd: false, toastMsg: payload.reason || null });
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
      syncAndroidPresence();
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
