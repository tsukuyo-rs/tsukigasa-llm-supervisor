    // Tsukigasa LLM Supervisor（月暈） 内蔵 Web UI スクリプト（外部依存ゼロ）
    (() => {
      const MAX_LOGS = 100;
      const STORAGE_KEY_REFRESH = "llm_sup_refresh_ms";
      const STORAGE_KEY_HISTORY = "llm_sup_history_secs";
      const STORAGE_KEY_CHART_ORDER = "llm_sup_chart_order";
      const STORAGE_KEY_CHART_HEIGHTS = "llm_sup_chart_heights";
      const STORAGE_KEY_CHART_LAYOUT = "llm_sup_chart_layout";
      const STORAGE_KEY_TABLE_WIDTHS = "llm_sup_table_widths";
      const STORAGE_KEY_JOBS_HEIGHT = "llm_sup_jobs_height";
      const STORAGE_KEY_PANEL_LAYOUT = "llm_sup_panel_layout";
      const STORAGE_KEY_PANEL_HEIGHTS = "llm_sup_panel_heights";
      const STORAGE_KEY_SHOW_METERS = "llm_sup_show_meters";
      const STORAGE_KEY_EXPORT_FORMAT = "llm_sup_export_format";
      const STORAGE_KEY_TRANSPORT_MODE = "llm_sup_transport_mode";
      const STORAGE_KEY_DEFAULT_BACKEND = "llm_sup_default_backend";
      const DEFAULT_CHART_ORDER = ["tps", "vram"];
      const DEFAULT_CHART_HEIGHT = 110;
      const DEFAULT_JOBS_HEIGHT = 300;
      const DEFAULT_PANEL_LAYOUT = [
        { id: "panel-telemetry", span: "col-12" },
        { id: "panel-resources", span: "col-6" },
        { id: "panel-queue", span: "col-6" },
        { id: "panel-jobs", span: "col-12" },
        { id: "panel-logs", span: "col-12" },
      ];
      const PHASE_COLORS = {
        thinking:   { stroke: "#a855f7", fill: "rgba(168, 85, 247, 0.24)" },
        generating: { stroke: "#38bdf8", fill: "rgba(56, 189, 248, 0.20)" },
        tool_call:  { stroke: "#fb923c", fill: "rgba(251, 146, 60, 0.22)" },
        prefill:    { stroke: "#14b8a6", fill: "rgba(20, 184, 166, 0.20)" },
        preparing:  { stroke: "#f59e0b", fill: "rgba(245, 158, 11, 0.20)" },
        queued:     { stroke: "#eab308", fill: "rgba(234, 179, 8, 0.16)" },
        idle:       { stroke: "#64748b", fill: "rgba(100, 116, 139, 0.12)" },
      };
      const savedRefreshRaw = localStorage.getItem(STORAGE_KEY_REFRESH);
      const savedRefresh = savedRefreshRaw !== null ? Number(savedRefreshRaw) : NaN;
      const savedHistory = Number(localStorage.getItem(STORAGE_KEY_HISTORY));
      const savedTransport = localStorage.getItem(STORAGE_KEY_TRANSPORT_MODE);
      const state = {
        jobs: new Map(),
        jobPhases: new Map(),
        liveText: new Map(),
        logs: [],
        tpsHistory: [],
        vramHistory: [],
        refreshMs: [0, 50, 250, 500, 1000, 2000, 5000].includes(savedRefresh) ? savedRefresh : 1000,
        historySecs: [30, 60, 120, 300].includes(savedHistory) ? savedHistory : 60,
        transportMode: savedTransport === "http" ? "http" : "ws",
        defaultBackend: localStorage.getItem(STORAGE_KEY_DEFAULT_BACKEND) || "",
        monitorTimerId: null,
        uiPreparing: false,
        localVramActivity: null,
        hasLoadedModels: false,
        activePhaseKey: "idle",
        latestTps: 0,
        latestTpsAt: 0,
        latestVramBreakdown: null,
        lastResources: null,
        prevModelWeightsBytes: null,
        transientVramAct: null,
        transientVramActUntil: 0,
        prevQueueScores: new Map(),
        tableDefaultWidths: new Map(),
        activeTelemetryWid: null,
        activeTelemetryStartedAt: null,
        pollingResources: false,
        pollingQueue: false,
        warnCount: 0,
        activeTool: "-",
        backends: [],
        chatMessages: [],
        activeChatWid: null,
        uiSessionId: `ui-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
        councilParticipants: [],
        activeCouncilWid: null,
        councilTurns: [],
        openThinkingKeys: new Set(),
      };

      function findModelCapability(modelId, backend) {
        return (state.modelCapabilities || []).find(
          (c) =>
            (backend && c.backend === backend && c.model_id === modelId) ||
            c.model_id === modelId ||
            `${c.backend}:${c.model_id}` === modelId
        );
      }

      function formatModelDisplayName(modelId, backend) {
        const cap = findModelCapability(modelId, backend);
        if (cap?.display_name?.source === "manual" && cap.display_name.value) {
          return `${cap.display_name.value} (${modelId})`;
        }
        return modelId;
      }

      function formatSupportsThinkingBadge(supportsObj) {
        const val = supportsObj?.value;
        if (val === true) return { cls: "st-completed", label: "対応" };
        if (val === false) return { cls: "vram-state-idle", label: "非対応" };
        return { cls: "st-queued", label: "未確認" };
      }

      const MODEL_COMPAT_WARN_MAP = {
        "preload-model": "preload-compat-warn",
        "chat-model": "chat-compat-warn",
        "council-add-model": "council-compat-warn",
      };

      function updateModelCompatWarning(backendSelectId, modelSelectId) {
        const warnId = MODEL_COMPAT_WARN_MAP[modelSelectId];
        if (!warnId) return;
        const warnEl = $(warnId);
        const bSel = $(backendSelectId);
        const mSel = $(modelSelectId);
        if (!warnEl || !bSel || !mSel) return;
        const cap = findModelCapability(mSel.value, bSel.value);
        if (cap && cap.compatibility && cap.compatibility.supported === false) {
          const reason = cap.compatibility.reason || "このバックエンドではロードできません";
          warnEl.textContent = `対応外: ${reason}`;
          warnEl.title = reason;
          warnEl.style.display = "";
        } else {
          warnEl.textContent = "";
          warnEl.title = "";
          warnEl.style.display = "none";
        }
      }

      function syncModelDropdown(backendSelectId, modelSelectId) {
        const bSel = $(backendSelectId);
        const mSel = $(modelSelectId);
        if (!bSel || !mSel) return;
        const selectedBackend = bSel.value;
        const prevModel = mSel.value;
        const group = state.backends.find((g) => g.backend === selectedBackend) || state.backends[0];
        const models = group ? (group.models || []) : [];
        mSel.innerHTML = models.length
          ? models.map((m) => {
              const cap = findModelCapability(m, selectedBackend);
              const unsup = cap && cap.compatibility && cap.compatibility.supported === false;
              const label = formatModelDisplayName(m, selectedBackend) + (unsup ? " [対応外]" : "");
              return `<option value="${esc(m)}">${esc(label)}</option>`;
            }).join("")
          : '<option value="">(利用可能モデルなし)</option>';
        if (prevModel && models.includes(prevModel)) {
          mSel.value = prevModel;
        }
        updateModelCompatWarning(backendSelectId, modelSelectId);
      }

      function getMaxPoints() {
        const interval = state.refreshMs > 0 ? state.refreshMs : 1000;
        return Math.max(10, Math.min(2000, Math.round((state.historySecs * 1000) / interval)));
      }

      function renderBackendSelectors(backends) {
        const all = backends || [];
        const usable = all.filter((g) => g.available !== false);
        state.backends = usable.length ? usable : all;
        const defSel = $("opt-default-backend");
        if (defSel) {
          defSel.innerHTML = state.backends.length
            ? state.backends.map((g) => `<option value="${esc(g.backend)}">${esc(g.backend)}</option>`).join("")
            : '<option value="ollama">ollama</option>';
          if (state.defaultBackend && state.backends.some((g) => g.backend === state.defaultBackend)) {
            defSel.value = state.defaultBackend;
          } else if (state.backends.length) {
            state.defaultBackend = state.backends[0].backend;
            defSel.value = state.defaultBackend;
          }
        }
        for (const [bId, mId] of [
          ["preload-backend", "preload-model"],
          ["chat-backend", "chat-model"],
          ["council-add-backend", "council-add-model"],
        ]) {
          const bSel = $(bId);
          if (!bSel) continue;
          const prev = bSel.value;
          bSel.innerHTML = state.backends.length
            ? state.backends.map((g) => `<option value="${esc(g.backend)}">${esc(g.backend)}</option>`).join("")
            : '<option value="ollama">ollama</option>';
          if (prev && state.backends.some((g) => g.backend === prev)) {
            bSel.value = prev;
          } else if (state.defaultBackend && state.backends.some((g) => g.backend === state.defaultBackend)) {
            bSel.value = state.defaultBackend;
          }
          syncModelDropdown(bId, mId);
        }
        const chairSel = $("council-chair");
        if (chairSel) {
          const prevChair = chairSel.value;
          const allModels = [];
          for (const g of state.backends) {
            for (const m of (g.models || [])) {
              allModels.push(`${g.backend}:${m}`);
            }
          }
          chairSel.innerHTML = '<option value="">(議長なし)</option>' +
            allModels.map((fm) => `<option value="${esc(fm)}">${esc(fm)}</option>`).join("");
          if (prevChair && allModels.includes(prevChair)) {
            chairSel.value = prevChair;
          }
        }
      }

      function drawLineChart(canvasId, points, opts) {
        const canvas = $(canvasId);
        if (!canvas) return;
        const ctx = canvas.getContext("2d");
        const w = canvas.width;
        const h = canvas.height;
        ctx.clearRect(0, 0, w, h);

        // グリッド線描画（水平3本＋垂直6本＝10秒刻み）
        ctx.strokeStyle = "#1e293b";
        ctx.lineWidth = 1;
        for (let i = 1; i <= 3; i++) {
          const y = Math.round((h * i) / 4);
          ctx.beginPath();
          ctx.moveTo(0, y);
          ctx.lineTo(w, y);
          ctx.stroke();
        }
        for (let i = 1; i < 6; i++) {
          const x = Math.round((w * i) / 6);
          ctx.beginPath();
          ctx.moveTo(x, 0);
          ctx.lineTo(x, h);
          ctx.stroke();
        }

        const maxVal = opts.fixedMax || Math.max(10, ...points, (opts.warnLine || 0) * 2);

        // 警告基準線
        if (opts.warnLine != null) {
          const wy = h - Math.min(h - 4, Math.max(4, (opts.warnLine / maxVal) * (h - 14) + 6));
          ctx.save();
          ctx.setLineDash([4, 4]);
          ctx.strokeStyle = "#ef4444";
          ctx.beginPath();
          ctx.moveTo(0, wy);
          ctx.lineTo(w, wy);
          ctx.stroke();
          ctx.restore();
        }

        // Y軸上限ラベル
        ctx.fillStyle = "#64748b";
        ctx.font = "10px Consolas, monospace";
        const maxLabel = opts.unit ? `${Math.round(maxVal)}${opts.unit}` : `${Math.round(maxVal)}`;
        ctx.fillText(maxLabel, 4, 11);

        if (!points.length) return;
        const padX = 6;
        const padTop = 8;
        const padBottom = 6;
        const usableW = w - padX * 2;
        const usableH = h - padTop - padBottom;
        const maxPoints = getMaxPoints();
        const stepX = usableW / Math.max(1, maxPoints - 1);
        const startSlot = Math.max(0, maxPoints - points.length);

        const coords = points.map((val, idx) => {
          const x = padX + (startSlot + idx) * stepX;
          const clamped = Math.max(0, Math.min(val, maxVal));
          const y = h - padBottom - (clamped / maxVal) * usableH;
          return { x, y };
        });

        // 薄い面塗りつぶし
        ctx.save();
        ctx.fillStyle = opts.fillColor || "rgba(56, 189, 248, 0.14)";
        ctx.beginPath();
        ctx.moveTo(coords[0].x, h - padBottom);
        for (const c of coords) ctx.lineTo(c.x, c.y);
        ctx.lineTo(coords[coords.length - 1].x, h - padBottom);
        ctx.closePath();
        ctx.fill();
        ctx.restore();

        // 折れ線
        ctx.strokeStyle = opts.color || "#38bdf8";
        ctx.lineWidth = 2;
        ctx.beginPath();
        coords.forEach((c, idx) => {
          if (idx === 0) ctx.moveTo(c.x, c.y);
          else ctx.lineTo(c.x, c.y);
        });
        ctx.stroke();

        // 最新点ドット
        const last = coords[coords.length - 1];
        ctx.fillStyle = opts.color || "#38bdf8";
        ctx.beginPath();
        ctx.arc(last.x, last.y, 3, 0, Math.PI * 2);
        ctx.fill();
      }

      async function retryJobById(workingId) {
        if (!workingId) return;
        try {
          const out = await apiFetch(`/api/jobs/${encodeURIComponent(workingId)}/retry`, {
            method: "POST",
          });
          appendLog("info", `リトライ投入 [${shortId(workingId)}] -> 新規 [${shortId(out.working_id)}]`);
          showToast({
            level: "info",
            title: "リトライ投入完了",
            message: `新規ジョブ [${shortId(out.working_id)}] をキューへ追加しました`,
            retryable: false,
          });
          if (typeof refreshJobs === "function") refreshJobs().catch(() => {});
          if (typeof refreshQueue === "function") refreshQueue().catch(() => {});
        } catch (e) {
          appendLog("err", `リトライ投入に失敗: ${e.message}`);
          showToast({
            level: "err",
            title: "リトライ失敗",
            message: e.message,
            retryable: false,
          });
        }
      }

      function showToast({ level = "info", title = "通知", message = "", workingId = "", retryable = false } = {}) {
        const container = $("toast-container");
        if (!container) return;
        // 画面上のトースト数を上限 6 件に制限
        while (container.children.length >= 6) {
          container.removeChild(container.firstChild);
        }
        const item = document.createElement("div");
        item.className = `toast-item ${level === "err" ? "toast-err" : level === "warn" ? "toast-warn" : ""}`;

        const head = document.createElement("div");
        head.className = "toast-head";
        const titleEl = document.createElement("span");
        titleEl.textContent = title;
        const closeBtn = document.createElement("button");
        closeBtn.type = "button";
        closeBtn.className = "secondary toast-btn";
        closeBtn.textContent = "閉じる";
        closeBtn.addEventListener("click", () => item.remove());
        head.appendChild(titleEl);
        head.appendChild(closeBtn);

        const msgEl = document.createElement("div");
        msgEl.className = "toast-msg";
        msgEl.textContent = message;

        item.appendChild(head);
        item.appendChild(msgEl);

        if (retryable && workingId) {
          const actions = document.createElement("div");
          actions.className = "toast-actions";
          const retryBtn = document.createElement("button");
          retryBtn.type = "button";
          retryBtn.className = "toast-btn";
          retryBtn.textContent = "リトライ";
          retryBtn.addEventListener("click", () => {
            retryBtn.disabled = true;
            retryJobById(workingId).finally(() => item.remove());
          });
          actions.appendChild(retryBtn);
          item.appendChild(actions);
        }

        container.appendChild(item);
        // リトライ可能な異常通知は長めに残す（30秒）、通常通知は 8 秒で自動消去
        const ttl = retryable ? 30000 : level === "err" ? 15000 : 8000;
        setTimeout(() => {
          if (item.parentNode) item.remove();
        }, ttl);
      }

