      function renderResources(r) {
        if (!r) return;
        state.lastResources = r;
        $("vram-source-badge").textContent = `source: ${r.vram_source || "unknown"}`;
        const total = r.vram_total_bytes;
        const free = r.vram_free_bytes;
        const used = total != null && free != null ? Math.max(0, total - free) : null;
        $("vram-text").textContent = total != null
          ? `${fmtMiB(used)} / ${fmtMiB(total)}`
          : "未取得";
        const pct = total && used != null ? Math.min(100, Math.round((used / total) * 100)) : 0;

        // モデル重み・KV キャッシュ推計・その他の内訳スタックバー描画
        const wBytes = Number(r.vram_model_weights_bytes || 0);
        const kvBytes = Number(r.vram_kv_cache_bytes || 0);
        const otherBytes = Number(r.vram_other_bytes || 0);
        const denom = total && total > 0 ? total : Math.max(1, wBytes + kvBytes + otherBytes);
        const wPct = Math.min(100, (wBytes / denom) * 100);
        const kvPct = Math.min(100 - wPct, (kvBytes / denom) * 100);
        const otherPct = Math.min(100 - wPct - kvPct, (otherBytes / denom) * 100);
        $("vram-seg-model").style.width = `${wPct.toFixed(2)}%`;
        $("vram-seg-kv").style.width = `${kvPct.toFixed(2)}%`;
        $("vram-seg-other").style.width = `${otherPct.toFixed(2)}%`;
        const models = r.loaded_models || [];
        const hasMeasuredKv = models.some((m) => typeof m.kv_cache_bytes === "number" && m.kv_cache_bytes > 0);
        $("legend-model").textContent = `モデル: ${fmtMiB(wBytes)}`;
        $("legend-kv").textContent = `${hasMeasuredKv ? "KV(実測)" : "KV(推計)"}: ${fmtMiB(kvBytes)}`;
        $("legend-other").textContent = `その他: ${fmtMiB(otherBytes)}`;
        // VRAM モデル領域をモデルごとの区切り線付きセグメントで描画
        const vramModelWrap = $("vram-seg-model");
        if (vramModelWrap) {
          if (models.length === 0 || wPct <= 0.01) {
            vramModelWrap.innerHTML = "";
          } else {
            const sumV = models.reduce((acc, m) => acc + (m.size_vram_bytes || 0), 0);
            const palette = ["#38bdf8", "#0284c7", "#60a5fa", "#2563eb"];
            vramModelWrap.innerHTML = models.map((m, idx) => {
              const share = sumV > 0 ? ((m.size_vram_bytes || 0) / sumV) * 100 : (100 / models.length);
              const label = formatModelDisplayName(m.name);
              const color = palette[idx % palette.length];
              return `<div class="bar-seg-item" style="width:${share.toFixed(2)}%;background:${color};" title="${esc(label)}: ${esc(fmtMiB(m.size_vram_bytes || 0))}"></div>`;
            }).join("");
          }
        }
        state.hasLoadedModels = models.length > 0;

        // モデル重みの実測増減（±64 MiB 超）を検知し、モデル管理外からのロード／アンロードも色分け補完する
        const nowMs = Date.now();
        if (state.prevModelWeightsBytes !== null) {
          const diffBytes = wBytes - state.prevModelWeightsBytes;
          const threshold = 64 * 1024 * 1024;
          if (diffBytes >= threshold) {
            state.transientVramAct = "loading";
            state.transientVramActUntil = nowMs + 2000;
          } else if (diffBytes <= -threshold) {
            state.transientVramAct = "unloading";
            state.transientVramActUntil = nowMs + 2000;
          }
        }
        state.prevModelWeightsBytes = wBytes;
        const autoDiffAct = (state.transientVramAct && nowMs < state.transientVramActUntil)
          ? state.transientVramAct
          : null;

        // ロード中・開放中・推論中・モデル保持中・未ロードの状態色分け
        const activity = state.localVramActivity
          ? state.localVramActivity
          : ((r.vram_activity && r.vram_activity !== "idle")
            ? r.vram_activity
            : (autoDiffAct || (state.uiPreparing ? "loading" : "idle")));
        updateVramActivityBadge(activity, state.hasLoadedModels);

        $("vram-pct-now").textContent = total != null ? `now: ${pct}%` : "now: -";
        if (total != null) {
          state.latestVramBreakdown = {
            modelPct: wPct,
            kvPct: kvPct,
            otherPct: otherPct,
            totalPct: pct,
            activity,
          };
        }

        $("concurrency-text").textContent = `${r.allow_multi_model_load ? "複数許可" : "単一基本"} / 同時 ${r.max_concurrent_inferences}`;
        $("ram-offload-text").textContent = r.allow_ram_offload
          ? `オフロード: 有効 (${fmtMiB(r.ram_offload_budget_bytes)})`
          : "オフロード: VRAM完結";

        // RAM 分離バー更新（灰=OS実使用 / 緑=モデルRAM[オフロード+キャッシュ](モデル別区切り) / シアン=OSキャッシュ済）
        const OFFLOAD_THRESHOLD_BYTES = 64 * 1024 * 1024;
        const ramTotal = r.ram_total_bytes ?? null;
        const ramFree = r.ram_free_bytes ?? null;
        const ramModels = r.ram_cached_models || [];
        const ramCached = r.ram_cached_bytes || 0;
        const ramOsCacheTotal = r.ram_os_cache_bytes ?? 0;

        // ロード中モデルの RAM オフロード量（size_bytes > size_vram_bytes の差分）を算出
        const offloadByName = new Map();
        let ramOffloadTotal = 0;
        for (const m of models) {
          const totalB = Number(m.size_bytes || 0);
          const vramB = Number(m.size_vram_bytes || 0);
          const diff = (totalB > 0 && vramB > 0 && (totalB - vramB) >= OFFLOAD_THRESHOLD_BYTES)
            ? (totalB - vramB)
            : 0;
          if (diff > 0) {
            offloadByName.set(m.name, diff);
            ramOffloadTotal += diff;
          }
        }

        // RAM バーに表示するモデル別エントリ（オフロード実行中 ＋ RAM スワップキャッシュ常駐、同一モデル重複排除）
        const ramBarMap = new Map();
        for (const [name, bytes] of offloadByName.entries()) {
          ramBarMap.set(name, { name, bytes, kind: "オフロード" });
        }
        let ramCachedExtra = 0;
        for (const rm of ramModels) {
          const cBytes = Number(rm.size_bytes || 0);
          if (cBytes <= 0) continue;
          const existing = ramBarMap.get(rm.name);
          if (existing) {
            // オフロード実行中かつキャッシュ常駐時は大きい方を採用（二重計上防止）
            if (cBytes > existing.bytes) {
              ramCachedExtra += (cBytes - existing.bytes);
              existing.bytes = cBytes;
            }
            existing.kind = "オフロード+キャッシュ";
          } else {
            ramBarMap.set(rm.name, { name: rm.name, bytes: cBytes, kind: "キャッシュ" });
            ramCachedExtra += cBytes;
          }
        }
        const ramBarItems = Array.from(ramBarMap.values());

        // GlobalMemoryStatusEx の ramFree はスタンバイキャッシュを空きに含めるため、
        // OS実使用（ramActiveTotal）からオフロード実行中モデル分のみ差し引いて「OS・他アプリ」とする
        const ramActiveTotal = (ramTotal != null && ramFree != null) ? Math.max(0, ramTotal - ramFree) : 0;
        const ramOffloadClamped = ramTotal != null ? Math.min(ramOffloadTotal, ramActiveTotal) : ramOffloadTotal;
        const ramOther = Math.max(0, ramActiveTotal - ramOffloadClamped);
        const ramModelTotal = ramOffloadClamped + ramCachedExtra;
        const ramOsCacheOther = Math.max(0, ramOsCacheTotal - ramCached);
        if ($("ram-usage-text")) {
          $("ram-usage-text").textContent = ramTotal != null
            ? `${(ramActiveTotal / (1024 ** 3)).toFixed(1)} / ${(ramTotal / (1024 ** 3)).toFixed(1)} GiB`
            : `${fmtMiB(ramModelTotal)}`;
        }
        const ramDenom = (ramTotal && ramTotal > 0) ? ramTotal : Math.max(1, ramOther + ramModelTotal + ramOsCacheOther);
        const ramOtherPct = Math.min(100, (ramOther / ramDenom) * 100);
        const ramCachePct = Math.min(100 - ramOtherPct, (ramModelTotal / ramDenom) * 100);
        const ramOsCachePct = Math.min(100 - ramOtherPct - ramCachePct, (ramOsCacheOther / ramDenom) * 100);
        if ($("ram-seg-other")) $("ram-seg-other").style.width = `${ramOtherPct.toFixed(2)}%`;
        const ramCacheWrap = $("ram-seg-cache");
        if (ramCacheWrap) {
          ramCacheWrap.style.width = `${ramCachePct.toFixed(2)}%`;
          if (ramBarItems.length === 0 || ramCachePct <= 0.01) {
            ramCacheWrap.innerHTML = "";
          } else {
            const sumR = ramBarItems.reduce((acc, item) => acc + (item.bytes || 0), 0);
            const rPalette = ["#10b981", "#059669", "#34d399", "#047857"];
            ramCacheWrap.innerHTML = ramBarItems.map((item, idx) => {
              const share = sumR > 0 ? ((item.bytes || 0) / sumR) * 100 : (100 / ramBarItems.length);
              const label = formatModelDisplayName(item.name);
              const color = rPalette[idx % rPalette.length];
              return `<div class="bar-seg-item" style="width:${share.toFixed(2)}%;background:${color};" title="${esc(label)} (RAM ${esc(item.kind)}): ${esc(fmtMiB(item.bytes || 0))}"></div>`;
            }).join("");
          }
        }
        if ($("ram-seg-os-cache")) $("ram-seg-os-cache").style.width = `${ramOsCachePct.toFixed(2)}%`;
        if ($("legend-ram-other")) $("legend-ram-other").textContent = `OS・他アプリ: ${(ramOther / (1024 ** 3)).toFixed(1)} GiB`;
        if ($("legend-ram-cache")) $("legend-ram-cache").textContent = `モデルRAM: ${fmtMiB(ramModelTotal)}`;
        if ($("legend-ram-os-cache")) $("legend-ram-os-cache").textContent = `OSキャッシュ済: ${(ramOsCacheOther / (1024 ** 3)).toFixed(1)} GiB`;

        // SSD ⇄ RAM ⇄ VRAM データフロー図更新
        const effectiveFlow = state.localDataFlow
          || ((r.data_flow && r.data_flow !== "idle") ? r.data_flow : (
            activity === "loading"
              ? (ramModels.length > 0 ? "ram_to_vram" : "ssd_to_vram")
              : (activity === "unloading" ? "vram_release" : "idle")
          ));
        updateHvFlowDiagram(effectiveFlow, {
          vramPct: pct,
          vramCount: models.length,
          ramCachedBytes: ramModelTotal,
          ramCount: ramBarItems.length,
          inferActive: !!state.uiGenerating,
        });

        // VRAM モデル ＋ RAM オフロード ＋ RAM キャッシュモデルの統合一覧を構築
        const mergedMap = new Map();
        for (const m of models) {
          const offloadB = offloadByName.get(m.name) || 0;
          mergedMap.set(m.name, {
            name: m.name,
            inVram: true,
            inRam: false,
            inRamOffload: offloadB > 0,
            vramBytes: m.size_vram_bytes || 0,
            offloadRamBytes: offloadB,
            ramBytes: 0,
            context_length: m.context_length ?? null,
          });
        }
        for (const rm of ramModels) {
          const existing = mergedMap.get(rm.name);
          if (existing) {
            existing.inRam = true;
            existing.ramBytes = rm.size_bytes || 0;
          } else {
            mergedMap.set(rm.name, {
              name: rm.name,
              inVram: false,
              inRam: true,
              inRamOffload: false,
              vramBytes: 0,
              offloadRamBytes: 0,
              ramBytes: rm.size_bytes || 0,
              context_length: null,
            });
          }
        }
        const mergedList = Array.from(mergedMap.values());

        const tbody = $("loaded-models-body");
        if (!mergedList.length) {
          tbody.innerHTML = '<tr><td colspan="6" class="muted">ロード済みモデルなし（VRAM / RAM）</td></tr>';
          return;
        }
        tbody.innerHTML = mergedList.map((m) => {
          const cap = findModelCapability(m.name);
          const thinkVer = cap?.think_mode?.verification || "unverified";
          const stBadge = formatSupportsThinkingBadge(cap?.supports_thinking);
          const vBadge = formatVerificationBadge(thinkVer);
          const displayLabel = formatModelDisplayName(m.name);
          const thinkHtml = cap
            ? `<span class="status-badge ${esc(stBadge.cls)}">${esc(stBadge.label)}</span> <span class="status-badge ${esc(vBadge.cls)}">${esc(vBadge.label)}</span>`
            : '<span class="muted">-</span>';
          const locBadge = (m.inVram && (m.inRam || m.inRamOffload))
            ? `<span class="status-badge badge-both">${m.inRamOffload && !m.inRam ? "VRAM + RAM(オフロード)" : "VRAM + RAM"}</span>`
            : (m.inVram
              ? '<span class="status-badge badge-vram">VRAM</span>'
              : '<span class="status-badge badge-ram">RAM</span>');
          const ramDisplayBytes = m.inRamOffload
            ? Math.max(m.offloadRamBytes, m.ramBytes)
            : m.ramBytes;
          const sizeText = (m.inVram && (m.inRam || m.inRamOffload))
            ? `V:${fmtMiB(m.vramBytes)} / R:${fmtMiB(ramDisplayBytes)}`
            : (m.inVram ? fmtMiB(m.vramBytes) : fmtMiB(m.ramBytes));
          const unloadMode = $("unload-mode-select")?.value || "all";
          const actionBtns = [];
          if (!m.inVram && m.inRam) {
            actionBtns.push(`<button class="small" data-vram-load="${esc(m.name)}">VRAMへ</button>`);
          }
          if (unloadMode === "all" && (m.inVram || m.inRam)) {
            actionBtns.push(`<button class="danger small" data-unload-one="${esc(m.name)}" data-in-vram="${m.inVram ? "1" : "0"}" data-in-ram="${m.inRam ? "1" : "0"}">モデル解放</button>`);
          } else if (unloadMode === "vram_only" && m.inVram) {
            actionBtns.push(`<button class="danger small" data-unload-one="${esc(m.name)}" data-in-vram="1" data-in-ram="0">VRAM解放</button>`);
          } else if (unloadMode === "ram_only" && m.inRam) {
            actionBtns.push(`<button class="secondary small" data-ram-unload="${esc(m.name)}">RAM解放</button>`);
          }
          return `
          <tr>
            <td class="mono">${esc(displayLabel)}</td>
            <td>${locBadge}</td>
            <td class="mono">${esc(sizeText)}</td>
            <td class="mono">${esc(m.context_length ?? "-")}</td>
            <td>${thinkHtml}</td>
            <td><div style="display:flex;gap:4px;flex-wrap:wrap;align-items:center;">${actionBtns.join("")}</div></td>
          </tr>
        `;
        }).join("");
        tbody.querySelectorAll("button[data-vram-load]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const model = btn.getAttribute("data-vram-load");
            setLocalVramActivity("loading");
            state.localDataFlow = "ram_to_vram";
            try {
              const out = await apiFetch("/api/models/preload", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ model: `llama-cpp:${model}` }),
              });
              state.localVramActivity = null;
              state.localDataFlow = null;
              renderResources(out.resources);
              appendLog("info", `RAM キャッシュから VRAM へロードしました: ${model}`);
            } catch (e) {
              state.localVramActivity = null;
              state.localDataFlow = null;
              appendLog("err", `VRAM ロード失敗 (${model}): ${e.message}`);
            }
          });
        });
        tbody.querySelectorAll("button[data-ram-unload]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const model = btn.getAttribute("data-ram-unload");
            try {
              const out = await apiFetch("/api/models/ram_unload", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ model }),
              });
              renderResources(out.resources);
              appendLog("info", `RAM キャッシュから解放しました: ${model}`);
            } catch (e) {
              appendLog("err", `RAM 解放失敗 (${model}): ${e.message}`);
            }
          });
        });
        tbody.querySelectorAll("button[data-unload-one]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const model = btn.getAttribute("data-unload-one");
            const inVram = btn.getAttribute("data-in-vram") === "1";
            const mode = $("unload-mode-select")?.value || "all";
            const alsoRam = mode === "all";
            if (!inVram && alsoRam) {
              try {
                const out = await apiFetch("/api/models/ram_unload", {
                  method: "POST",
                  headers: { "Content-Type": "application/json" },
                  body: JSON.stringify({ model }),
                });
                renderResources(out.resources);
                appendLog("info", `RAM キャッシュから解放しました: ${model}`);
              } catch (e) {
                appendLog("err", `RAM 解放失敗 (${model}): ${e.message}`);
              }
              return;
            }
            setLocalVramActivity("unloading");
            try {
              const out = await apiFetch("/api/models/unload", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ model, also_unload_ram: alsoRam }),
              });
              state.localVramActivity = null;
              renderResources(out.resources);
              loadModelCapabilities().catch(() => {});
              appendLog("info", `${alsoRam ? "モデルを完全解放" : "VRAM から解放"}しました: ${model}`);
            } catch (e) {
              state.localVramActivity = null;
              updateVramActivityBadge("idle", state.hasLoadedModels);
              appendLog("err", `モデル解放失敗 (${model}): ${e.message}`);
            }
          });
        });
      }

      function updateHvFlowDiagram(flow, info) {
        const lSsdRam = $("hv-line-ssd-ram");
        const lRamVram = $("hv-line-ram-vram");
        const lVramRam = $("hv-line-vram-ram");
        const lSsdVram = $("hv-line-ssd-vram");
        const nSsd = $("hv-node-ssd");
        const nRam = $("hv-node-ram");
        const nVram = $("hv-node-vram");
        const stEl = $("hv-flow-status");
        if (!lSsdRam || !nVram) return;

        for (const el of [lSsdRam, lRamVram, lVramRam, lSsdVram]) {
          el?.classList.remove("active", "reverse");
        }
        for (const n of [nSsd, nRam, nVram]) {
          n?.classList.remove("active-cyan", "active-amber", "active-green", "active-red");
        }

        if ($("hv-ram-sub")) {
          $("hv-ram-sub").textContent = `${fmtMiB(info.ramCachedBytes || 0)} (${info.ramCount || 0}件)`;
        }
        if ($("hv-vram-sub")) {
          $("hv-vram-sub").textContent = `${info.vramPct ?? 0}% (${info.vramCount || 0}件)`;
        }

        let statusText = "待機中 (idle)";
        if (flow === "ssd_to_ram") {
          lSsdRam.classList.add("active");
          nSsd.classList.add("active-cyan");
          nRam.classList.add("active-cyan");
          statusText = "SSD ━━▶ RAM プリウォーム中";
        } else if (flow === "ram_to_vram") {
          lRamVram.classList.add("active");
          nRam.classList.add("active-amber");
          nVram.classList.add("active-amber");
          statusText = "RAM ━━▶ VRAM 高速スワップ中";
        } else if (flow === "ssd_to_vram") {
          lSsdVram.classList.add("active");
          nSsd.classList.add("active-amber");
          nVram.classList.add("active-amber");
          statusText = "SSD ━━▶ VRAM ロード中";
        } else if (flow === "vram_to_ram" || flow === "vram_release") {
          lVramRam.classList.add("active");
          nVram.classList.add("active-red");
          if (flow === "vram_to_ram") nRam.classList.add("active-cyan");
          statusText = flow === "vram_to_ram" ? "VRAM ━━▶ RAM 退避中" : "VRAM アンロード解放中";
        } else if (info.inferActive) {
          nVram.classList.add("active-green");
          statusText = "GPU / VRAM 推論稼働中";
        } else if ((info.ramCount || 0) > 0 || (info.vramCount || 0) > 0) {
          if ((info.ramCount || 0) > 0) nRam.classList.add("active-cyan");
          if ((info.vramCount || 0) > 0) nVram.classList.add("active-green");
          statusText = `待機中（VRAM:${info.vramCount || 0} / RAM:${info.ramCount || 0}）`;
        }
        if (stEl) stEl.textContent = statusText;
      }

      function saveTableWidths() {
        const data = {};
        document.querySelectorAll("table.resizable[id]").forEach((table) => {
          data[table.id] = Array.from(table.querySelectorAll("thead th")).map((th) => th.style.width || "");
        });
        localStorage.setItem(STORAGE_KEY_TABLE_WIDTHS, JSON.stringify(data));
      }

      function restoreTableWidths() {
        let saved = null;
        try { saved = JSON.parse(localStorage.getItem(STORAGE_KEY_TABLE_WIDTHS) || "null"); } catch {}
        if (!saved) return;
        document.querySelectorAll("table.resizable[id]").forEach((table) => {
          const widths = saved[table.id];
          if (!Array.isArray(widths)) return;
          const ths = Array.from(table.querySelectorAll("thead th"));
          ths.forEach((th, i) => {
            if (widths[i]) th.style.width = widths[i];
          });
        });
      }

      function resetTableWidths() {
        localStorage.removeItem(STORAGE_KEY_TABLE_WIDTHS);
        document.querySelectorAll("table.resizable[id]").forEach((table) => {
          const defs = state.tableDefaultWidths.get(table.id) || [];
          const ths = Array.from(table.querySelectorAll("thead th"));
          ths.forEach((th, i) => {
            th.style.width = defs[i] || "";
          });
        });
      }

      function initResizableTables() {
        document.querySelectorAll("table.resizable").forEach((table) => {
          const ths = Array.from(table.querySelectorAll("thead th"));
          if (table.id && !state.tableDefaultWidths.has(table.id)) {
            state.tableDefaultWidths.set(table.id, ths.map((th) => th.style.width || ""));
          }
          ths.forEach((th) => {
            if (th.querySelector(".col-resizer")) return;
            const handle = document.createElement("div");
            handle.className = "col-resizer";
            handle.title = "ドラッグして列幅を変更";
            handle.addEventListener("mousedown", (e) => {
              e.preventDefault();
              const startX = e.clientX;
              const startW = th.getBoundingClientRect().width;
              handle.classList.add("resizing");
              const onMove = (ev) => {
                const nextW = Math.max(48, Math.round(startW + (ev.clientX - startX)));
                th.style.width = `${nextW}px`;
              };
              const onUp = () => {
                handle.classList.remove("resizing");
                document.removeEventListener("mousemove", onMove);
                document.removeEventListener("mouseup", onUp);
                saveTableWidths();
              };
              document.addEventListener("mousemove", onMove);
              document.addEventListener("mouseup", onUp);
            });
            th.appendChild(handle);
          });
        });
        restoreTableWidths();
      }

      function applyChartHeight(chartId, heightPx) {
        const clamped = Math.max(80, Math.min(420, Math.round(heightPx)));
        const canvas = $(chartId === "tps" ? "tps-chart" : "vram-chart");
        if (!canvas) return;
        canvas.height = clamped;
        canvas.style.height = `${clamped}px`;
      }

      function syncChartCanvasWidths() {
        for (const cid of ["tps-chart", "vram-chart"]) {
          const canvas = $(cid);
          if (!canvas) continue;
          const rectW = Math.round(canvas.getBoundingClientRect().width);
          if (rectW >= 200 && canvas.width !== rectW) {
            canvas.width = rectW;
          }
        }
      }

      function saveChartLayout() {
        const grid = $("telemetry-chart-grid");
        if (grid) {
          const order = Array.from(grid.querySelectorAll(".chart-box")).map((b) => b.getAttribute("data-chart-id"));
          localStorage.setItem(STORAGE_KEY_CHART_ORDER, JSON.stringify(order));
          const layout = grid.classList.contains("layout-col") ? "col" : "row";
          localStorage.setItem(STORAGE_KEY_CHART_LAYOUT, layout);
        }
        const heights = {
          tps: $("tps-chart") ? $("tps-chart").height : DEFAULT_CHART_HEIGHT,
          vram: $("vram-chart") ? $("vram-chart").height : DEFAULT_CHART_HEIGHT,
        };
        localStorage.setItem(STORAGE_KEY_CHART_HEIGHTS, JSON.stringify(heights));
      }

      function restoreChartLayout() {
        const grid = $("telemetry-chart-grid");
        if (grid) {
          const layout = localStorage.getItem(STORAGE_KEY_CHART_LAYOUT);
          if (layout === "col") grid.classList.add("layout-col");
          else grid.classList.remove("layout-col");

          let order = null;
          try { order = JSON.parse(localStorage.getItem(STORAGE_KEY_CHART_ORDER) || "null"); } catch {}
          if (Array.isArray(order)) {
            order.forEach((cid) => {
              const box = grid.querySelector(`.chart-box[data-chart-id="${cid}"]`);
              if (box) grid.appendChild(box);
            });
          }
        }
        let heights = null;
        try { heights = JSON.parse(localStorage.getItem(STORAGE_KEY_CHART_HEIGHTS) || "null"); } catch {}
        if (heights && typeof heights === "object") {
          if (heights.tps) applyChartHeight("tps", Number(heights.tps));
          if (heights.vram) applyChartHeight("vram", Number(heights.vram));
        }
        syncChartCanvasWidths();
      }

      function resetChartLayout() {
        localStorage.removeItem(STORAGE_KEY_CHART_ORDER);
        localStorage.removeItem(STORAGE_KEY_CHART_HEIGHTS);
        localStorage.removeItem(STORAGE_KEY_CHART_LAYOUT);
        const grid = $("telemetry-chart-grid");
        if (grid) {
          grid.classList.remove("layout-col");
          DEFAULT_CHART_ORDER.forEach((cid) => {
            const box = grid.querySelector(`.chart-box[data-chart-id="${cid}"]`);
            if (box) grid.appendChild(box);
          });
        }
        applyChartHeight("tps", DEFAULT_CHART_HEIGHT);
        applyChartHeight("vram", DEFAULT_CHART_HEIGHT);
        syncChartCanvasWidths();
        redrawAllCharts();
      }

