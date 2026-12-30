      function drawVramStackedChart(canvasId, samples) {
        const canvas = $(canvasId);
        if (!canvas) return;
        const ctx = canvas.getContext("2d");
        const w = canvas.width;
        const h = canvas.height;
        ctx.clearRect(0, 0, w, h);

        // グリッド線描画（水平3本＋垂直6本）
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

        ctx.fillStyle = "#64748b";
        ctx.font = "10px Consolas, monospace";
        ctx.fillText("100%", 4, 11);

        if (!samples.length) return;
        const padX = 6;
        const padTop = 8;
        const padBottom = 6;
        const usableW = w - padX * 2;
        const usableH = h - padTop - padBottom;
        const maxPoints = getMaxPoints();
        const stepX = usableW / Math.max(1, maxPoints - 1);
        const startSlot = Math.max(0, maxPoints - samples.length);
        const yOf = (pct) => h - padBottom - (Math.max(0, Math.min(100, pct)) / 100) * usableH;

        const pts = samples.map((s, idx) => {
          const x = padX + (startSlot + idx) * stepX;
          const o = s.otherPct || 0;
          const m = o + (s.modelPct || 0);
          const k = Math.min(100, m + (s.kvPct || 0));
          return { x, y0: h - padBottom, yO: yOf(o), yM: yOf(m), yK: yOf(k), act: s.activity || "idle" };
        });

        // ロード中(黄)・解放中(赤)の連続区間を 1 枚の矩形に結合して描画（縦縞・モアレ防止）
        const halfStep = stepX * 0.5;
        let runIdx = 0;
        while (runIdx < pts.length) {
          const act = pts[runIdx].act;
          if (act !== "loading" && act !== "unloading") {
            runIdx += 1;
            continue;
          }
          let runEnd = runIdx;
          while (runEnd + 1 < pts.length && pts[runEnd + 1].act === act) {
            runEnd += 1;
          }
          const x0 = Math.round(Math.max(padX, pts[runIdx].x - halfStep));
          const x1 = Math.round(Math.min(w - padX, pts[runEnd].x + halfStep));
          const bandW = Math.max(2, x1 - x0);
          ctx.fillStyle = act === "loading" ? "rgba(245, 158, 11, 0.24)" : "rgba(239, 68, 68, 0.24)";
          ctx.fillRect(x0, padTop, bandW, usableH);
          // 結合した 1 区間の左端・右端のみに境界ラインを描画
          ctx.strokeStyle = act === "loading" ? "rgba(245, 158, 11, 0.65)" : "rgba(239, 68, 68, 0.65)";
          ctx.lineWidth = 1;
          ctx.beginPath();
          ctx.moveTo(x0 + 0.5, padTop);
          ctx.lineTo(x0 + 0.5, h - padBottom);
          ctx.moveTo(x0 + bandW - 0.5, padTop);
          ctx.lineTo(x0 + bandW - 0.5, h - padBottom);
          ctx.stroke();
          runIdx = runEnd + 1;
        }

        const fillBand = (topKey, botKey, fillStyle) => {
          ctx.save();
          ctx.fillStyle = fillStyle;
          ctx.beginPath();
          ctx.moveTo(pts[0].x, pts[0][botKey]);
          for (const p of pts) ctx.lineTo(p.x, p[topKey]);
          for (let i = pts.length - 1; i >= 0; i--) ctx.lineTo(pts[i].x, pts[i][botKey]);
          ctx.closePath();
          ctx.fill();
          ctx.restore();
        };

        // 下から順に：その他(グレー・最下部ベース) -> モデル重み(青) -> KV(紫)
        fillBand("yO", "y0", "rgba(100, 116, 139, 0.38)");
        fillBand("yM", "yO", "rgba(56, 189, 248, 0.45)");
        fillBand("yK", "yM", "rgba(168, 85, 247, 0.52)");

        // 境界ライン（その他上端・モデル重み上端）
        const strokeSeries = (key, color, lw) => {
          ctx.strokeStyle = color;
          ctx.lineWidth = lw;
          ctx.beginPath();
          pts.forEach((p, i) => (i === 0 ? ctx.moveTo(p.x, p[key]) : ctx.lineTo(p.x, p[key])));
          ctx.stroke();
        };
        strokeSeries("yO", "#64748b", 1.1);
        strokeSeries("yM", "#38bdf8", 1.2);

        // 合計上端ライン（ロード中=黄・開放中=赤・通常=紫）
        for (let i = 1; i < pts.length; i++) {
          const p0 = pts[i - 1];
          const p1 = pts[i];
          ctx.strokeStyle = p1.act === "loading" ? "#f59e0b" : (p1.act === "unloading" ? "#ef4444" : "#a855f7");
          ctx.lineWidth = p1.act === "idle" ? 1.5 : 2.5;
          ctx.beginPath();
          ctx.moveTo(p0.x, p0.yK);
          ctx.lineTo(p1.x, p1.yK);
          ctx.stroke();
        }

        const last = pts[pts.length - 1];
        ctx.fillStyle = last.act === "loading" ? "#f59e0b" : (last.act === "unloading" ? "#ef4444" : "#a855f7");
        ctx.beginPath();
        ctx.arc(last.x, last.yK, 3, 0, Math.PI * 2);
        ctx.fill();
      }

      function drawTpsPhaseChart(canvasId, samples) {
        const canvas = $(canvasId);
        if (!canvas) return;
        const ctx = canvas.getContext("2d");
        const w = canvas.width;
        const h = canvas.height;
        ctx.clearRect(0, 0, w, h);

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

        const vals = samples.map((s) => s.tps || 0);
        const maxVal = Math.max(10, ...vals, 4);

        // 低速警告基準線 (2.0 t/s)
        const wy = h - Math.min(h - 4, Math.max(4, (2.0 / maxVal) * (h - 14) + 6));
        ctx.save();
        ctx.setLineDash([4, 4]);
        ctx.strokeStyle = "#ef4444";
        ctx.beginPath();
        ctx.moveTo(0, wy);
        ctx.lineTo(w, wy);
        ctx.stroke();
        ctx.restore();

        ctx.fillStyle = "#64748b";
        ctx.font = "10px Consolas, monospace";
        ctx.fillText(`${Math.round(maxVal)} t/s`, 4, 11);

        if (!samples.length) return;
        const padX = 6;
        const padTop = 8;
        const padBottom = 6;
        const usableW = w - padX * 2;
        const usableH = h - padTop - padBottom;
        const maxPoints = getMaxPoints();
        const stepX = usableW / Math.max(1, maxPoints - 1);
        const startSlot = Math.max(0, maxPoints - samples.length);
        const baseY = h - padBottom;

        const pts = samples.map((s, idx) => {
          const x = padX + (startSlot + idx) * stepX;
          const clamped = Math.max(0, Math.min(s.tps || 0, maxVal));
          const y = baseY - (clamped / maxVal) * usableH;
          return { x, y, phase: s.phase || "idle" };
        });

        // 同じフェーズが連続する区間を 1 つのパスに結合して塗りつぶし＋折れ線描画（縦縞防止）
        let segStart = 1;
        while (segStart < pts.length) {
          const phase = pts[segStart].phase;
          let segEnd = segStart;
          while (segEnd + 1 < pts.length && pts[segEnd + 1].phase === phase) {
            segEnd += 1;
          }
          const col = PHASE_COLORS[phase] || PHASE_COLORS.idle;
          const firstPt = pts[segStart - 1];
          const lastPt = pts[segEnd];

          ctx.fillStyle = col.fill;
          ctx.beginPath();
          ctx.moveTo(firstPt.x, baseY);
          ctx.lineTo(firstPt.x, firstPt.y);
          for (let j = segStart; j <= segEnd; j++) {
            ctx.lineTo(pts[j].x, pts[j].y);
          }
          ctx.lineTo(lastPt.x, baseY);
          ctx.closePath();
          ctx.fill();

          ctx.strokeStyle = col.stroke;
          ctx.lineWidth = 2;
          ctx.beginPath();
          ctx.moveTo(firstPt.x, firstPt.y);
          for (let j = segStart; j <= segEnd; j++) {
            ctx.lineTo(pts[j].x, pts[j].y);
          }
          ctx.stroke();

          segStart = segEnd + 1;
        }

        const last = pts[pts.length - 1];
        const lastCol = PHASE_COLORS[last.phase] || PHASE_COLORS.idle;
        ctx.fillStyle = lastCol.stroke;
        ctx.beginPath();
        ctx.arc(last.x, last.y, 3, 0, Math.PI * 2);
        ctx.fill();
      }

      function updateTelemetryMeters() {
        const tpsCard = $("tps-meter-card");
        if (!tpsCard || tpsCard.classList.contains("hidden")) return;

        // 生成速度メーター
        const now = Date.now();
        const isStreaming = state.activeTelemetryWid != null && (now - state.latestTpsAt) <= 2500;
        const curTps = isStreaming ? state.latestTps : 0;
        const peakTps = state.tpsHistory.length ? Math.max(...state.tpsHistory.map((s) => s.tps || 0), curTps) : curTps;
        const scaleMax = Math.max(20, Math.ceil(peakTps / 10) * 10);
        const tpsPct = Math.max(0, Math.min(100, (curTps / scaleMax) * 100));
        const pKey = state.activeTelemetryWid ? state.activePhaseKey : "idle";
        const pCol = (PHASE_COLORS[pKey] || PHASE_COLORS.idle).stroke;

        const tpsArc = $("tps-meter-arc");
        if (tpsArc) {
          tpsArc.setAttribute("stroke-dasharray", `${tpsPct.toFixed(2)} 100`);
          tpsArc.setAttribute("stroke", curTps > 0 && curTps < 2.0 ? "#f59e0b" : pCol);
        }
        // 低速警告 2.0 t/s の目盛り線位置を計算（240° スイープ: 開始角 210° 〜 終了角 -30°）
        const warnTick = $("tps-meter-warn-tick");
        if (warnTick) {
          const warnFrac = Math.max(0, Math.min(1, 2.0 / scaleMax));
          const ang = ((210 - 240 * warnFrac) * Math.PI) / 180;
          const cx = 110;
          const cy = 102;
          warnTick.setAttribute("x1", (cx + Math.cos(ang) * 72).toFixed(1));
          warnTick.setAttribute("y1", (cy - Math.sin(ang) * 72).toFixed(1));
          warnTick.setAttribute("x2", (cx + Math.cos(ang) * 96).toFixed(1));
          warnTick.setAttribute("y2", (cy - Math.sin(ang) * 96).toFixed(1));
        }
        $("tps-meter-scale").textContent = `0 - ${scaleMax}`;
        $("tps-meter-value").textContent = curTps.toFixed(1);
        $("tps-meter-phase").textContent = pKey;
        $("tps-meter-sub").textContent = `peak: ${peakTps.toFixed(1)} t/s / warn: 2.0 t/s`;

        // VRAM 使用率メーター（灰:その他 / 青:モデル / 紫:KV）
        const br = state.latestVramBreakdown;
        const vCard = $("vram-meter-card");
        const vAct = $("vram-meter-act");
        if (vCard) vCard.classList.remove("vram-loading", "vram-unloading");
        if (!br) {
          $("vram-meter-other").setAttribute("stroke-dasharray", "0 100");
          $("vram-meter-model").setAttribute("stroke-dasharray", "0 100");
          $("vram-meter-kv").setAttribute("stroke-dasharray", "0 100");
          $("vram-meter-value").textContent = "-";
          $("vram-meter-detail").textContent = "未取得";
          return;
        }
        const oPct = Math.max(0, Math.min(100, br.otherPct || 0));
        const mPct = Math.max(0, Math.min(100 - oPct, br.modelPct || 0));
        const kPct = Math.max(0, Math.min(100 - oPct - mPct, br.kvPct || 0));
        const otherEl = $("vram-meter-other");
        const modelEl = $("vram-meter-model");
        const kvEl = $("vram-meter-kv");
        otherEl.setAttribute("stroke-dasharray", `${oPct.toFixed(2)} 100`);
        otherEl.setAttribute("stroke-dashoffset", "0");
        modelEl.setAttribute("stroke-dasharray", `${mPct.toFixed(2)} 100`);
        modelEl.setAttribute("stroke-dashoffset", `${(-oPct).toFixed(2)}`);
        kvEl.setAttribute("stroke-dasharray", `${kPct.toFixed(2)} 100`);
        kvEl.setAttribute("stroke-dashoffset", `${(-(oPct + mPct)).toFixed(2)}`);
        $("vram-meter-value").textContent = `${br.totalPct}%`;
        $("vram-meter-detail").textContent = $("vram-text").textContent || "-";
        if (br.activity === "loading") {
          if (vCard) vCard.classList.add("vram-loading");
          if (vAct) vAct.textContent = "ロード中";
        } else if (br.activity === "unloading") {
          if (vCard) vCard.classList.add("vram-unloading");
          if (vAct) vAct.textContent = "開放中";
        } else if (vAct) {
          vAct.textContent = $("vram-activity-badge").textContent || "待機";
        }
      }

      function redrawAllCharts() {
        drawTpsPhaseChart("tps-chart", state.tpsHistory);
        drawVramStackedChart("vram-chart", state.vramHistory);
        updateTelemetryMeters();
      }

      function tickTelemetryCharts() {
        const now = Date.now();
        // 直近 2.5 秒以内にチャンク到着がなければ現在速度は 0 t/s とみなす
        const isStreaming = state.activeTelemetryWid != null && (now - state.latestTpsAt) <= 2500;
        const currentTps = isStreaming ? state.latestTps : 0;
        const currentPhase = state.activeTelemetryWid != null ? state.activePhaseKey : "idle";
        if (!isStreaming) {
          const el = $("kpi-tps");
          if (el) {
            el.textContent = "0.0 t/s";
            el.style.color = (PHASE_COLORS[currentPhase] || PHASE_COLORS.idle).stroke;
          }
        }
        const maxPoints = getMaxPoints();
        state.tpsHistory.push({ tps: currentTps, phase: currentPhase });
        while (state.tpsHistory.length > maxPoints) state.tpsHistory.shift();
        const peak = state.tpsHistory.length ? Math.max(...state.tpsHistory.map((s) => s.tps || 0)) : 0;
        $("tps-peak").textContent = `peak: ${peak.toFixed(1)} t/s`;

        if (state.latestVramBreakdown != null) {
          state.vramHistory.push({ ...state.latestVramBreakdown });
          while (state.vramHistory.length > maxPoints) state.vramHistory.shift();
        }
        redrawAllCharts();
      }

      function resolveJobPhase(ev) {
        const et = ev.event_type;
        const st = ev.status;
        if (et === "thinking") return { key: "thinking", label: "思考中 (thinking)" };
        if (et === "chunk") return { key: "generating", label: "本文生成中 (generating)" };
        if (et === "tool_call") return { key: "tool_call", label: `ツール実行中 (${ev.active_tool || "tool"})` };
        if (et === "preparing" || st === "preparing") return { key: "preparing", label: "準備中・ロード (preparing)" };
        if (et === "running" || et === "started") return { key: "prefill", label: "プリフィル中 (prefill)" };
        if (et === "queued" || st === "queued") return { key: "queued", label: "待機中 (queued)" };
        if (et === "completed" || st === "completed") return { key: "completed", label: "完了 (completed)" };
        if (et === "truncated" || st === "truncated") return { key: "truncated", label: "上限打ち切り (truncated)" };
        if (et === "failed" || st === "failed") return { key: "failed", label: "失敗 (failed)" };
        if (et === "cancelled" || st === "cancelled") return { key: "cancelled", label: "キャンセル済 (cancelled)" };
        if (st === "cancel_requested") return { key: "cancel_requested", label: "停止要求中 (cancel_requested)" };
        return { key: st || "idle", label: st || et || "-" };
      }

      function describeJobPhase(ev) {
        return resolveJobPhase(ev).label;
      }

      function updateTelemetryKpi(ev) {
        if (ev.working_id) {
          const phase = resolveJobPhase(ev);
          state.jobPhases.set(ev.working_id, phase);
          const badge = $("telemetry-job-badge");
          badge.textContent = `対象ジョブ: ${shortId(ev.working_id)} — ${phase.label}`;
          badge.className = `pill mono st-${phase.key}`;
          if (["queued", "preparing", "running", "started", "chunk", "thinking", "tool_call"].includes(ev.event_type) || ["queued", "preparing", "running"].includes(ev.status)) {
            state.activePhaseKey = phase.key;
            if (state.activeTelemetryWid !== ev.working_id) {
              state.activeTelemetryWid = ev.working_id;
              state.activeTelemetryStartedAt = Date.now() - (ev.elapsed_ms != null ? Number(ev.elapsed_ms) : 0);
            } else if (ev.elapsed_ms != null) {
              state.activeTelemetryStartedAt = Date.now() - Number(ev.elapsed_ms);
            }
          }
          if (["completed", "truncated", "failed", "cancelled"].includes(ev.event_type)) {
            if (state.activeTelemetryWid === ev.working_id) {
              state.activeTelemetryWid = null;
              state.activeTelemetryStartedAt = null;
              state.activePhaseKey = "idle";
              state.latestTps = 0;
            }
          }
          if (!state.localVramActivity && !state.uiPreparing) {
            updateVramActivityBadge("idle", state.hasLoadedModels);
          }
        }
        if (ev.tokens_per_sec != null) {
          const tps = Number(ev.tokens_per_sec);
          state.latestTps = tps;
          state.latestTpsAt = Date.now();
          const el = $("kpi-tps");
          el.textContent = `${tps.toFixed(1)} t/s`;
          const pCol = PHASE_COLORS[state.activePhaseKey] || PHASE_COLORS.generating;
          el.style.color = tps < 2.0 ? "#f59e0b" : pCol.stroke;
        }
        if (ev.ttft_ms != null) {
          $("kpi-ttft").textContent = `${ev.ttft_ms} ms`;
        }
        if (ev.output_tokens != null) {
          $("kpi-out-tokens").textContent = `${ev.output_tokens} tok`;
        }
        if (ev.elapsed_ms != null) {
          $("kpi-elapsed").textContent = `${(ev.elapsed_ms / 1000).toFixed(1)} s`;
        }
        if (ev.event_type === "tool_call" && ev.active_tool) {
          state.activeTool = `${ev.active_tool} (#${ev.tool_iteration ?? 1})`;
        } else if (["chunk", "completed", "truncated", "failed", "cancelled"].includes(ev.event_type)) {
          state.activeTool = "-";
        }
        if (ev.event_type === "warning") {
          state.warnCount += 1;
        }
        $("kpi-tool-warn").textContent = `${state.activeTool} / ${state.warnCount}`;
      }

      const $ = (id) => document.getElementById(id);

      function fmtMiB(bytes) {
        if (bytes == null) return "-";
        return `${Math.round(bytes / (1024 * 1024))} MiB`;
      }

      function shortId(id) {
        return id && id.length > 12 ? id.slice(0, 8) + "…" : (id || "-");
      }

      function esc(str) {
        return String(str ?? "")
          .replace(/&/g, "&amp;")
          .replace(/</g, "&lt;")
          .replace(/>/g, "&gt;")
          .replace(/"/g, "&quot;")
          .replace(/'/g, "&#39;");
      }

      function appendLog(level, msg) {
        const ts = new Date().toLocaleTimeString("ja-JP", { hour12: false });
        state.logs.push({ ts, level, msg });
        if (state.logs.length > MAX_LOGS) state.logs.shift();
        const box = $("event-log");
        box.innerHTML = state.logs
          .map((l) => `<div class="log-line log-${esc(l.level)}">[${esc(l.ts)}] ${esc(l.msg)}</div>`)
          .join("");
        box.scrollTop = box.scrollHeight;
      }

      async function apiFetch(path, options = {}) {
        const res = await fetch(path, options);
        const data = await res.json().catch(() => ({}));
        if (!res.ok) {
          throw new Error(data.error || `HTTP ${res.status}`);
        }
        return data;
      }

      function updateVramActivityBadge(activity, hasLoaded) {
        const barWrap = $("vram-bar-wrap");
        const actBadge = $("vram-activity-badge");
        const vramChartBox = $("vram-chart-box");
        if (!barWrap || !actBadge) return;

        barWrap.classList.remove("vram-loading", "vram-unloading");
        actBadge.className = "status-badge";
        if (vramChartBox) vramChartBox.classList.remove("vram-loading", "vram-unloading");

        if (activity === "loading") {
          barWrap.classList.add("vram-loading");
          if (vramChartBox) vramChartBox.classList.add("vram-loading");
          actBadge.classList.add("vram-state-loading");
          actBadge.textContent = "ロード中";
        } else if (activity === "unloading") {
          barWrap.classList.add("vram-unloading");
          if (vramChartBox) vramChartBox.classList.add("vram-unloading");
          actBadge.classList.add("vram-state-unloading");
          actBadge.textContent = "開放中";
        } else if (state.activeTelemetryWid && state.activePhaseKey && state.activePhaseKey !== "idle") {
          const ph = state.jobPhases.get(state.activeTelemetryWid);
          actBadge.classList.add(`st-${state.activePhaseKey}`);
          actBadge.textContent = ph ? `推論中: ${ph.label.split(" ")[0]}` : "推論中";
        } else if (hasLoaded) {
          actBadge.classList.add("vram-state-loaded");
          actBadge.textContent = "モデル保持中";
        } else {
          actBadge.classList.add("vram-state-idle");
          actBadge.textContent = "未ロード";
        }
      }

      function setLocalVramActivity(activity) {
        state.localVramActivity = activity;
        if (state.latestVramBreakdown) {
          state.latestVramBreakdown.activity = activity || "idle";
        }
        updateVramActivityBadge(activity || "idle", state.hasLoadedModels);
      }

