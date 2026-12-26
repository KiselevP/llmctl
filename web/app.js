(() => {
  const $ = (id) => document.getElementById(id);
  let formInitialized = false;
  let lastConfigKey = "";
  let currentTab = "llm";
  let lastSnap = null;
  let catalogSelectKey = "";

  const fmtBytes = (b) => {
    if (b == null || b < 0) return "—";
    if (b >= 1073741824) return `${(b / 1073741824).toFixed(2)} GB`;
    if (b >= 1048576) return `${(b / 1048576).toFixed(1)} MB`;
    if (b >= 1024) return `${(b / 1024).toFixed(0)} KB`;
    return `${b} B`;
  };
  const fmtInt = (n) => (n || 0).toLocaleString("ru-RU");

  async function postJson(url, body) {
    const res = await fetch(url, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body || {}),
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok || data.ok === false) {
      showError(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  function showError(msg) {
    const el = $("alert-banner");
    el.textContent = msg;
    el.classList.remove("hidden");
  }

  function clearError() {
    $("alert-banner").classList.add("hidden");
  }

  function primaryAlias(m) {
    return (m.aliases && m.aliases.length > 0) ? m.aliases[0] : m.model;
  }

  function renderModels(snap) {
    const cat = snap.catalog || { llm: [], speech: [] };
    $("tab-llm").textContent = `Language (${cat.llm.length})`;
    $("tab-speech").textContent = `Speech (${cat.speech.length})`;
    $("tab-llm").classList.toggle("active", currentTab === "llm");
    $("tab-speech").classList.toggle("active", currentTab === "speech");

    const list = currentTab === "llm" ? cat.llm : cat.speech;
    const container = $("models-list");
    container.innerHTML = "";

    const activeAlias = snap.engine?.state === "running" ? (snap.engine.model || "").toLowerCase() : null;
    const dlState = snap.download || { state: "idle" };
    const isDownloading = dlState.state === "downloading";

    list.forEach((m) => {
      const alias = primaryAlias(m);
      const isActive = activeAlias && (
        alias.toLowerCase() === activeAlias ||
        m.model.toLowerCase() === activeAlias ||
        (m.aliases || []).some((a) => a.toLowerCase() === activeAlias)
      );
      const isThisDownloading = isDownloading && (dlState.model || "").toLowerCase() === alias.toLowerCase();

      const row = document.createElement("div");
      row.className = `model-row${isActive ? " active" : ""}`;

      const main = document.createElement("div");
      main.className = "model-main";

      const title = document.createElement("div");
      title.className = "model-title";
      const nameSpan = document.createElement("span");
      nameSpan.textContent = m.name;
      title.appendChild(nameSpan);

      if (isActive) {
        const b = document.createElement("span");
        b.className = "pill active";
        b.textContent = "Активна";
        title.appendChild(b);
      } else if (m.installed) {
        const b = document.createElement("span");
        b.className = "pill ok";
        b.textContent = "Установлена";
        title.appendChild(b);
      } else {
        const b = document.createElement("span");
        b.className = "pill missing";
        b.textContent = "Не скачана";
        title.appendChild(b);
      }

      if (m.download_bytes) {
        const sb = document.createElement("span");
        sb.className = "pill size";
        sb.textContent = `${(m.download_bytes / 1e6).toFixed(0)} MB`;
        title.appendChild(sb);
      }

      main.appendChild(title);

      if (m.summary) {
        const desc = document.createElement("div");
        desc.className = "model-desc";
        desc.textContent = m.summary;
        main.appendChild(desc);
      }

      const meta = document.createElement("div");
      meta.className = "model-meta";
      meta.textContent = `${m.model} · aliases: ${(m.aliases || []).join(", ")}`;
      main.appendChild(meta);

      const actions = document.createElement("div");
      actions.className = "model-actions";

      if (isThisDownloading) {
        const btn = document.createElement("button");
        btn.className = "btn small danger";
        btn.textContent = "Отмена";
        btn.onclick = () => postJson("/admin/api/models/cancel", {});
        actions.appendChild(btn);
      } else if (m.installed) {
        const btn = document.createElement("button");
        btn.className = isActive ? "btn small" : "btn small primary";
        btn.textContent = isActive ? "Запущена" : "Запустить";
        btn.disabled = isActive || snap.engine?.state === "loading";
        btn.onclick = () => postJson("/admin/api/engine/switch", { model: alias, auto_pull: false });
        actions.appendChild(btn);
      } else {
        const btn = document.createElement("button");
        btn.className = "btn small";
        btn.textContent = "Скачать";
        btn.disabled = isDownloading;
        btn.onclick = () => postJson("/admin/api/models/pull", { model: alias, async: true });
        actions.appendChild(btn);
      }

      row.appendChild(main);
      row.appendChild(actions);
      container.appendChild(row);
    });

    // Populate default model <select>
    const allModels = [...cat.llm, ...cat.speech];
    const newSelectKey = allModels.map((m) => `${primaryAlias(m)}:${m.installed}`).join("|");
    if (newSelectKey !== catalogSelectKey) {
      const sel = $("cfg-model");
      const prevVal = snap.config.default_model;
      sel.innerHTML = "";
      allModels.forEach((m) => {
        const opt = document.createElement("option");
        const alias = primaryAlias(m);
        opt.value = alias;
        opt.textContent = `${m.installed ? "✓" : "↓"} ${m.name} (${alias})`;
        sel.appendChild(opt);
      });
      sel.value = prevVal;
      catalogSelectKey = newSelectKey;
    }
  }

  function render(snap) {
    lastSnap = snap;
    const st = snap.engine || { state: "unloaded" };
    const dl = snap.download || { state: "idle" };
    const dot = $("status-dot");
    dot.className = `dot ${dl.state === "downloading" ? "loading" : st.state}`;

    let activeText = "Остановлена";
    let statusText = "Unloaded";

    if (st.state === "running") {
      activeText = `${st.display_name || st.model} (:${st.port})`;
      statusText = "Running";
      clearError();
    } else if (st.state === "loading") {
      activeText = `${st.display_name || st.model}…`;
      statusText = "Loading";
    } else if (st.state === "error") {
      activeText = "Ошибка";
      statusText = "Error";
      showError(st.message || "Ошибка движка");
    } else if (dl.state === "failed") {
      showError(dl.error || "Ошибка загрузки");
    } else {
      clearError();
    }

    const dlBanner = $("download-banner");
    if (dl.state === "downloading") {
      dlBanner.classList.remove("hidden");
      $("dl-title").textContent = `Скачивание ${dl.display_name || dl.model}…`;
      $("dl-line").textContent = dl.last_line || "—";
    } else {
      dlBanner.classList.add("hidden");
    }

    $("active-engine").textContent = activeText;
    $("status-label").textContent = statusText;
    $("proxy-endpoint").textContent = `http://127.0.0.1:${snap.config.proxy_port}/v1`;

    $("btn-start").disabled = st.state === "running" || st.state === "loading" || dl.state === "downloading";
    $("btn-restart").disabled = st.state === "loading" || dl.state === "downloading";
    $("btn-unload").disabled = st.state === "unloaded";

    const m = snap.metrics || {};
    $("m-requests").textContent = fmtInt(m.total_requests);
    $("m-active").textContent = `Active: ${m.active_requests || 0}`;
    $("m-prompt").textContent = fmtInt(m.total_prompt_tokens);
    $("m-completion").textContent = `Out: ${fmtInt(m.total_completion_tokens)}`;
    $("m-cached").textContent = fmtInt(m.total_cached_tokens);
    $("m-cache-eff").textContent = `${(m.cache_efficiency_pct || 0).toFixed(1)}%`;

    $("m-tps").textContent = m.avg_tok_per_sec != null ? `${m.avg_tok_per_sec.toFixed(1)} tok/s` : "—";
    $("m-tps-last").textContent = m.last_tok_per_sec != null ? `Last: ${m.last_tok_per_sec.toFixed(1)} tok/s` : "Last: —";

    $("m-ttft").textContent = m.last_ttft_ms != null ? `${m.last_ttft_ms.toFixed(0)} ms` : "—";
    $("m-dur").textContent = m.last_duration_s != null ? `Last dur: ${m.last_duration_s.toFixed(2)}s` : "Last dur: —";

    const load = m.load_info;
    if (m.startup_time_s != null && load) {
      $("m-load-time").textContent = `Start: ${m.startup_time_s.toFixed(2)}s (mmap ${load.load_time_s.toFixed(2)}s)`;
    } else if (m.startup_time_s != null) {
      $("m-load-time").textContent = `Start: ${m.startup_time_s.toFixed(2)}s`;
    } else if (load) {
      $("m-load-time").textContent = `Load: ${load.load_time_s.toFixed(2)}s`;
    } else {
      $("m-load-time").textContent = "Load: —";
    }
    $("m-kv-info").textContent = load ? `${load.kv_mode} (${load.kv_mb.toFixed(0)} MB)` : `KV: ${snap.config.kv_mode}`;

    const totalBytes = snap.memory_pressure?.total_bytes || 16 * 1073741824;
    const freePct = snap.memory_pressure?.free_pct ?? 0;
    const liveFootprint = snap.engine_footprint_bytes > 0 ? snap.engine_footprint_bytes : 0;
    const modelBytes = liveFootprint || (load ? load.phys_gb * 1073741824 : 0);
    const kvBytes = load ? load.kv_mb * 1048576 : 0;

    const modelPct = Math.min(100, (modelBytes / totalBytes) * 100);
    const kvPct = Math.min(100 - modelPct, (kvBytes / totalBytes) * 100);
    const otherPct = Math.max(0, 100 - freePct - modelPct - kvPct);

    $("bar-model").style.width = `${modelPct.toFixed(2)}%`;
    $("bar-kv").style.width = `${kvPct.toFixed(2)}%`;
    $("bar-other").style.width = `${otherPct.toFixed(2)}%`;
    $("bar-free").style.width = `${freePct}%`;

    $("ram-summary").textContent = `RAM ${fmtBytes(totalBytes)} · ${freePct}% free`;
    if (liveFootprint && load) {
      $("leg-model").textContent = `${fmtBytes(liveFootprint)} (res ${load.res_gb.toFixed(2)} GB)`;
    } else if (liveFootprint) {
      $("leg-model").textContent = fmtBytes(liveFootprint);
    } else if (load) {
      $("leg-model").textContent = `${load.phys_gb.toFixed(2)} GB / res ${load.res_gb.toFixed(2)} GB`;
    } else {
      $("leg-model").textContent = "—";
    }
    $("leg-kv").textContent = load ? `${load.kv_mb.toFixed(1)} MB` : "—";
    $("leg-free").textContent = `${freePct}%`;
    $("leg-daemon").textContent = fmtBytes(snap.daemon_footprint_bytes);

    const guard = snap.ram_guard;
    const guardBox = $("ram-guard-box");
    if (guard && guard.low_memory) {
      guardBox.classList.remove("hidden");
      const ul = $("guard-list");
      ul.innerHTML = "";
      (guard.heavy_processes || []).forEach((p) => {
        const li = document.createElement("li");
        const mark = p.suspect ? " [suspect]" : "";
        li.textContent = `${p.name} (pid ${p.pid})${mark} — ${fmtBytes(p.footprint_bytes)}`;
        ul.appendChild(li);
      });
    } else {
      guardBox.classList.add("hidden");
    }

    const dc = snap.disk_cache || {};
    $("cache-studio").textContent = fmtBytes(dc.fermion_studio_bytes);
    $("cache-fermion-total").textContent = fmtBytes(dc.fermion_total_bytes);
    $("cache-speech").textContent = fmtBytes(dc.fermion_speech_bytes);
    $("cache-hf").textContent = fmtBytes(dc.hf_fermion_bytes);

    $("idle-info").textContent =
      snap.idle_seconds != null
        ? `Простой: ${Math.floor(snap.idle_seconds / 60)}м ${snap.idle_seconds % 60}с`
        : "Простой: —";

    renderModels(snap);

    const cfgKey = JSON.stringify(snap.config);
    if (
      !formInitialized ||
      (cfgKey !== lastConfigKey &&
        document.activeElement.tagName !== "INPUT" &&
        document.activeElement.tagName !== "SELECT")
    ) {
      $("cfg-model").value = snap.config.default_model;
      $("cfg-ctx").value = snap.config.ctx;
      $("cfg-kv").value = snap.config.kv_mode;
      $("cfg-effort").value = snap.config.effort || "default";
      $("cfg-tool-profile").value = snap.config.tool_profile || "default";
      $("cfg-idle").value = snap.config.idle_timeout_mins;
      $("cfg-ram-guard").value = snap.config.ram_guard_min_free_pct;
      formInitialized = true;
      lastConfigKey = cfgKey;
    }
  }

  $("tab-llm").onclick = () => { currentTab = "llm"; if (lastSnap) renderModels(lastSnap); };
  $("tab-speech").onclick = () => { currentTab = "speech"; if (lastSnap) renderModels(lastSnap); };
  $("btn-refresh-models").onclick = () => fetch("/admin/api/models?refresh=1");
  $("btn-cancel-dl").onclick = () => postJson("/admin/api/models/cancel", {});

  $("btn-start").onclick = () => postJson("/admin/api/engine/start", {});
  $("btn-restart").onclick = () => postJson("/admin/api/engine/restart", {});
  $("btn-unload").onclick = () => postJson("/admin/api/engine/stop", {});

  document.querySelectorAll("[data-clear]").forEach((btn) => {
    btn.onclick = async () => {
      const target = btn.getAttribute("data-clear");
      const data = await postJson("/admin/api/cache/clear", { target });
      if (data.ok) {
        $("cfg-msg").textContent = `Освобождено ${fmtBytes(data.freed_bytes)}`;
        setTimeout(() => ($("cfg-msg").textContent = ""), 3000);
      }
    };
  });

  $("cfg-form").onsubmit = async (e) => {
    e.preventDefault();
    const payload = {
      default_model: $("cfg-model").value,
      ctx: $("cfg-ctx").value,
      kv_mode: $("cfg-kv").value,
      effort: $("cfg-effort").value,
      tool_profile: $("cfg-tool-profile").value,
      idle_timeout_mins: Number($("cfg-idle").value),
      ram_guard_min_free_pct: Number($("cfg-ram-guard").value),
    };
    const data = await postJson("/admin/api/config", payload);
    if (data.ok) {
      $("cfg-msg").textContent = data.pi_synced
        ? "Сохранено и синхронизировано с Pi"
        : "Сохранено";
      setTimeout(() => ($("cfg-msg").textContent = ""), 3500);
    }
  };

  const statusEs = new EventSource("/admin/api/events");
  statusEs.onopen = () => { $("sse-badge").textContent = "SSE: live"; };
  statusEs.onerror = () => { $("sse-badge").textContent = "SSE: reconnecting…"; };
  statusEs.onmessage = (e) => {
    try { render(JSON.parse(e.data)); } catch (_) {}
  };

  const logsBox = $("logs-box");
  const lines = [];
  const logsEs = new EventSource("/admin/api/logs");
  logsEs.onmessage = (e) => {
    const atBottom = logsBox.scrollHeight - logsBox.scrollTop - logsBox.clientHeight < 40;
    lines.push(e.data);
    while (lines.length > 100) lines.shift();
    logsBox.textContent = lines.join("\n");
    if (atBottom) logsBox.scrollTop = logsBox.scrollHeight;
  };
})();
