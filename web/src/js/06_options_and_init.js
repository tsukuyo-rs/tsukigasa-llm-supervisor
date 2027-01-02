      function renderBackendModelsTable() {
        const tbody = $("opt-backend-models-body");
        if (!tbody) return;
        const selectedBackend = $("opt-default-backend").value || state.defaultBackend || "ollama";
        const rows = (state.modelCapabilities || []).filter((m) => m.backend === selectedBackend);
        if (!rows.length) {
          tbody.innerHTML = '<tr><td colspan="9" class="muted">このバックエンドに利用可能なモデルがありません</td></tr>';
          return;
        }
        tbody.innerHTML = rows.map((m) => {
          const loadVal = m.load_state?.value || "unknown";
          const loadCls = loadVal === "loaded" ? "st-completed" : (loadVal === "unloaded" ? "vram-state-idle" : "st-queued");
          const thinkVal = m.think_mode?.value || "none";
          const thinkVer = m.think_mode?.verification || "unverified";
          const stBadge = formatSupportsThinkingBadge(m.supports_thinking);
          const vBadge = formatVerificationBadge(thinkVer);
          const selectVal = thinkVer === "manual_override"
            ? (thinkVal === "none" ? "none" : "bool")
            : "auto";
          const dispSrc = ["auto", "default", "manual"].includes(m.display_name?.source)
            ? m.display_name.source
            : "auto";
          const dispShown = m.display_name?.value || m.model_id;
          const dispVal = dispSrc === "manual" ? dispShown : "";
          const isUnsupported = m.compatibility?.supported === false;
          const unsupReason = m.compatibility?.reason || "このバックエンド非対応";
          const compatBadgeHtml = isUnsupported
            ? ` <span class="status-badge st-failed" title="${esc(unsupReason)}">対応外</span>`
            : "";
          const modelLabelHtml = `<span class="mono" title="元のモデルID: ${esc(m.model_id)}">${esc(dispShown)}</span>${compatBadgeHtml}`;
          const quantVal = m.quantization?.value || "";
          const quantHtml = quantVal
            ? `<span class="status-badge vram-state-idle">${esc(quantVal)}</span>`
            : '<span class="muted">-</span>';
          const maxCtxNum = Number(m.num_ctx?.max_context_length || 0);
          const maxCtxLabel = maxCtxNum > 0
            ? (maxCtxNum >= 1024 ? `${Math.round(maxCtxNum / 1024)}K` : `${maxCtxNum}`)
            : "";
          const maxCtxBadge = maxCtxLabel
            ? ` <span class="status-badge vram-state-idle" title="モデル最大コンテキスト長: ${maxCtxNum.toLocaleString()} トークン">最大${maxCtxLabel}</span>`
            : "";
          const kvqSummary = m.supported_kvq?.summary || "-";
          const kvqCapped = m.supported_kvq?.capped === true;
          const kvqHtml = kvqSummary !== "-"
            ? `<span class="status-badge ${kvqCapped ? "st-queued" : "vram-state-idle"}" title="${kvqCapped ? "フォールバック実測により記録された対応上限" : "バックエンド既定の対応 KV キャッシュ量子化"}">${esc(kvqSummary)}</span>${maxCtxBadge}`
            : (maxCtxBadge || '<span class="muted">-</span>');
          const isMoe = m.moe?.is_moe === true;
          const activeVal = m.moe?.active_params || "";
          const fullModel = `${m.backend}:${m.model_id}`;
          const moeHtml = (isMoe || activeVal)
            ? `<div style="display:flex;gap:4px;align-items:center;">
                <span class="status-badge st-thinking" title="MoE モデル">MoE</span>
                <input type="text" class="small" data-active-input-model="${esc(fullModel)}" value="${esc(activeVal)}" placeholder="例: A3B" style="width:62px;" />
                <button type="button" class="secondary small" data-active-save-model="${esc(fullModel)}">保存</button>
              </div>`
            : '<span class="muted">-</span>';
          const detectBtn = m.backend === "ollama"
            ? `<button type="button" class="secondary small" data-detect-model="${esc(m.model_id)}" data-detect-backend="${esc(m.backend)}">再検出</button>`
            : "";
          return `
            <tr>
              <td>${modelLabelHtml}</td>
              <td>
                <div style="display:flex;gap:4px;align-items:center;flex-wrap:wrap;">
                  <select class="small" data-disp-mode-model="${esc(fullModel)}">
                    <option value="auto"${dispSrc === "auto" ? " selected" : ""}>自動</option>
                    <option value="default"${dispSrc === "default" ? " selected" : ""}>デフォルト</option>
                    <option value="manual"${dispSrc === "manual" ? " selected" : ""}>手動</option>
                  </select>
                  <input type="text" class="small" data-disp-input-model="${esc(fullModel)}" value="${esc(dispVal)}" placeholder="${esc(m.model_id)}" style="width:128px;${dispSrc === "manual" ? "" : "display:none;"}" />
                  <button type="button" class="secondary small" data-disp-save-model="${esc(fullModel)}" style="${dispSrc === "manual" ? "" : "display:none;"}">保存</button>
                </div>
              </td>
              <td>${quantHtml}</td>
              <td>${kvqHtml}</td>
              <td>${moeHtml}</td>
              <td><span class="status-badge ${esc(loadCls)}">${esc(loadVal)}</span></td>
              <td><span class="status-badge ${esc(stBadge.cls)}">${esc(stBadge.label)}</span></td>
              <td><span class="status-badge ${esc(vBadge.cls)}">${esc(vBadge.label)}</span></td>
              <td>
                <div style="display:flex;gap:6px;align-items:center;">
                  <select class="small" data-think-model="${esc(fullModel)}">
                    <option value="auto"${selectVal === "auto" ? " selected" : ""}>AUTO</option>
                    <option value="bool"${selectVal === "bool" ? " selected" : ""}>ON</option>
                    <option value="none"${selectVal === "none" ? " selected" : ""}>OFF</option>
                  </select>
                  ${detectBtn}
                </div>
              </td>
            </tr>
          `;
        }).join("");

        tbody.querySelectorAll("select[data-disp-mode-model]").forEach((sel) => {
          sel.addEventListener("change", async () => {
            const model = sel.getAttribute("data-disp-mode-model");
            const input = tbody.querySelector(`input[data-disp-input-model="${CSS.escape(model)}"]`);
            const saveBtn = tbody.querySelector(`button[data-disp-save-model="${CSS.escape(model)}"]`);
            if (sel.value === "manual") {
              if (input) {
                input.style.display = "";
                input.focus();
              }
              if (saveBtn) saveBtn.style.display = "";
              return;
            }
            // 自動またはデフォルト設定へ切替・保存
            if (input) input.style.display = "none";
            if (saveBtn) saveBtn.style.display = "none";
            const nextMode = sel.value === "default" ? "default" : "auto";
            try {
              await apiFetch("/api/models/display_name", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ model, mode: nextMode, display_name: null }),
              });
              appendLog("info", `モデル表示名を${nextMode === "default" ? "デフォルト" : "自動"}設定へ変更しました: ${model}`);
              await loadModelCapabilities();
            } catch (e) {
              appendLog("err", `表示名更新失敗 (${model}): ${e.message}`);
            }
          });
        });

        tbody.querySelectorAll("button[data-disp-save-model]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const model = btn.getAttribute("data-disp-save-model");
            const input = tbody.querySelector(`input[data-disp-input-model="${CSS.escape(model)}"]`);
            const display_name = input ? input.value.trim() : "";
            try {
              await apiFetch("/api/models/display_name", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({
                  model,
                  mode: display_name ? "manual" : "auto",
                  display_name: display_name || null,
                }),
              });
              appendLog("info", display_name ? `モデル表示名を手動設定しました: ${model} -> ${display_name}` : `モデル表示名を自動設定へ戻しました: ${model}`);
              await loadModelCapabilities();
            } catch (e) {
              appendLog("err", `表示名更新失敗 (${model}): ${e.message}`);
            }
          });
        });

        tbody.querySelectorAll("button[data-active-save-model]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const model = btn.getAttribute("data-active-save-model");
            const input = tbody.querySelector(`input[data-active-input-model="${CSS.escape(model)}"]`);
            const active_params = input ? input.value.trim() : "";
            try {
              await apiFetch("/api/models/active_params", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({
                  model,
                  active_params: active_params || null,
                }),
              });
              appendLog("info", active_params ? `MoE アクティブパラメータを設定しました: ${model} -> ${active_params.toUpperCase()}` : `MoE アクティブパラメータを自動検出へ戻しました: ${model}`);
              await loadModelCapabilities();
            } catch (e) {
              appendLog("err", `MoE アクティブパラメータ更新失敗 (${model}): ${e.message}`);
            }
          });
        });

        tbody.querySelectorAll("select[data-think-model]").forEach((sel) => {
          sel.addEventListener("change", async () => {
            const model = sel.getAttribute("data-think-model");
            const think_mode = sel.value;
            try {
              await apiFetch("/api/models/think_mode", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ model, think_mode }),
              });
              appendLog("info", `思考制御を更新しました: ${model} -> ${think_mode}`);
              await loadModelCapabilities();
            } catch (e) {
              appendLog("err", `思考制御更新失敗 (${model}): ${e.message}`);
            }
          });
        });

        tbody.querySelectorAll("button[data-detect-model]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const model = btn.getAttribute("data-detect-model");
            const backend = btn.getAttribute("data-detect-backend");
            btn.disabled = true;
            btn.textContent = "検出中...";
            try {
              const out = await apiFetch("/api/models/detect_think", {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ backend, model }),
              });
              if (out.think_mode === "unknown") {
                appendLog("warn", `思考対応を取得できませんでした (${backend}:${model}) — Ollama 接続または /api/show 応答を確認してください`);
              } else {
                appendLog("info", `思考対応を再検出しました: ${backend}:${model} -> ${out.think_mode}`);
              }
              await loadModelCapabilities();
            } catch (e) {
              appendLog("err", `再検出失敗 (${model}): ${e.message}`);
            } finally {
              btn.disabled = false;
              btn.textContent = "再検出";
            }
          });
        });
      }

      async function loadModelCapabilities(force = false) {
        try {
          const out = await apiFetch(force ? "/api/models/capabilities?refresh=1" : "/api/models/capabilities");
          state.modelCapabilities = out.models || [];
          renderBackendModelsTable();
          for (const [bId, mId] of [
            ["preload-backend", "preload-model"],
            ["chat-backend", "chat-model"],
            ["council-add-backend", "council-add-model"],
          ]) {
            syncModelDropdown(bId, mId);
          }
          if (state.lastResources) renderResources(state.lastResources);
        } catch (e) {
          appendLog("err", `モデル能力一覧取得失敗: ${e.message}`);
        }
      }

      $("btn-opt-refresh-caps").addEventListener("click", () => {
        refreshModels(true).catch(() => {});
        loadModelCapabilities(true);
      });
      $("tab-options").addEventListener("click", () => loadModelCapabilities(false));

      $("opt-default-backend").addEventListener("change", async () => {
        state.defaultBackend = $("opt-default-backend").value || "ollama";
        localStorage.setItem(STORAGE_KEY_DEFAULT_BACKEND, state.defaultBackend);
        try {
          await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ active_backend: state.defaultBackend }),
          });
          appendLog("info", `アクティブバックエンドを切り替え・保存しました: ${state.defaultBackend}`);
        } catch (e) {
          appendLog("err", `アクティブバックエンド切替に失敗: ${e.message}`);
        }
        for (const [bId, mId] of [
          ["preload-backend", "preload-model"],
          ["chat-backend", "chat-model"],
          ["council-add-backend", "council-add-model"],
        ]) {
          const bSel = $(bId);
          if (bSel && state.backends.some((g) => g.backend === state.defaultBackend)) {
            bSel.value = state.defaultBackend;
            syncModelDropdown(bId, mId);
          }
        }
        renderBackendModelsTable();
        updateLoadStrategyVisibility();
        refreshResources();
      });

      $("opt-refresh-ms").addEventListener("change", () => {
        const nextMs = Number($("opt-refresh-ms").value);
        if (nextMs === 50 && !confirm("50 ms 更新は非推奨（CPU・バックエンド負荷が高くなります）です。本当に設定しますか？")) {
          $("opt-refresh-ms").value = String(state.refreshMs);
          return;
        }
        state.refreshMs = nextMs;
        localStorage.setItem(STORAGE_KEY_REFRESH, String(state.refreshMs));
        restartMonitorTimer();
        appendLog("info", state.refreshMs === 0 ? "グラフ・監視の自動更新を停止しました" : `グラフ・監視更新間隔を ${state.refreshMs}ms に変更しました`);
      });
      $("opt-history-secs").addEventListener("change", () => {
        state.historySecs = Number($("opt-history-secs").value);
        localStorage.setItem(STORAGE_KEY_HISTORY, String(state.historySecs));
        const maxPoints = getMaxPoints();
        while (state.tpsHistory.length > maxPoints) state.tpsHistory.shift();
        while (state.vramHistory.length > maxPoints) state.vramHistory.shift();
        updateOptionsUi();
        redrawAllCharts();
        appendLog("info", `グラフ履歴表示幅を ${state.historySecs} 秒に変更しました`);
      });

      $("btn-opt-reset-panels").addEventListener("click", () => {
        if (!confirm("監視ダッシュボード大枠パネルの配置・幅比率・高さを初期状態にリセットしますか？")) return;
        resetPanelLayout();
        appendLog("info", "ダッシュボード大枠パネルの配置・幅・高さを初期状態にリセットしました");
      });
      $("btn-opt-reset-charts").addEventListener("click", () => {
        if (!confirm("グラフの位置と高さを初期状態にリセットしますか？")) return;
        resetChartLayout();
        appendLog("info", "グラフの位置・高さを初期状態にリセットしました");
      });
      $("btn-opt-reset-colwidths").addEventListener("click", () => {
        if (!confirm("調停キュー・ジョブ監視テーブルの列幅と高さを初期状態にリセットしますか？")) return;
        resetTableWidths();
        resetJobsHeight();
        appendLog("info", "テーブル列幅・ジョブ監視の高さを初期状態にリセットしました");
      });

      $("btn-opt-reset-event-log").addEventListener("click", () => {
        if (!confirm("画面上のライブイベントログをリセットしますか？")) return;
        state.logs = [];
        $("event-log").innerHTML = "";
      });
      $("btn-opt-reset-telemetry").addEventListener("click", () => {
        if (!confirm("テレメトリグラフの履歴と警告カウントをリセットしますか？")) return;
        state.tpsHistory = [];
        state.vramHistory = [];
        state.warnCount = 0;
        $("tps-peak").textContent = "peak: -";
        $("kpi-tool-warn").textContent = `${state.activeTool} / 0`;
        redrawAllCharts();
        appendLog("info", "テレメトリグラフ履歴をリセットしました");
      });
      $("btn-opt-reset-jobs").addEventListener("click", async () => {
        if (!confirm("メモリ上の完了済みジョブ一覧をリセットしますか？（journal.jsonl は保持されます）")) return;
        try {
          const out = await apiFetch("/api/logs/reset", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ scope: "jobs" }),
          });
          await refreshJobs();
          appendLog("info", `ジョブ監視一覧をリセットしました（削除件数: ${out.removed ?? 0}）`);
        } catch (e) {
          appendLog("err", `ジョブ一覧リセット失敗: ${e.message}`);
        }
      });
      async function loadLogOptions() {
        try {
          const out = await apiFetch("/api/options");
          const opt = out.options || {};
          $("opt-record-transcript").checked = !!opt.record_transcript;
          $("opt-privacy-record").checked = opt.privacy_mask_record !== false;
          $("opt-privacy-export").checked = opt.privacy_mask_export !== false;
          const arb = out.arbiter || {};
          if (arb.rescue_wait_ui_secs != null) $("opt-rescue-ui-secs").value = String(arb.rescue_wait_ui_secs);
          if (arb.rescue_wait_agent_secs != null) $("opt-rescue-agent-secs").value = String(arb.rescue_wait_agent_secs);
          if (arb.rescue_max_deferrals != null) $("opt-rescue-max-def").value = String(arb.rescue_max_deferrals);
          if (arb.max_same_model_streak != null) $("opt-max-streak").value = String(arb.max_same_model_streak);
          if (opt.max_log_file_mb != null) $("opt-max-log-mb").value = String(opt.max_log_file_mb);
          const lim = out.limits || {};
          if (lim.max_job_exec_secs != null) $("opt-max-exec-secs").value = String(lim.max_job_exec_secs);
          if (lim.max_job_output_kib != null) $("opt-max-output-kib").value = String(lim.max_job_output_kib);
          const ro = out.retry_options || {};
          if ($("opt-exp-auto-retry")) $("opt-exp-auto-retry").checked = !!ro.experimental_auto_retry_on_low_entropy;
          if ($("opt-exp-auto-retry-max") && ro.experimental_auto_retry_max != null) {
            $("opt-exp-auto-retry-max").value = String(ro.experimental_auto_retry_max);
          }
          const vi = out.version_info || {};
          if ($("opt-version-info")) {
            const ver = vi.version ? `v${vi.version}` : "unknown";
            const prof = vi.profile || "unknown";
            const commit = vi.git_commit || "unknown";
            const apiV = vi.api_version != null ? `v${vi.api_version}` : "v1";
            $("opt-version-info").textContent = `Tsukigasa LLM Supervisor ${ver} | build: ${prof} | commit: ${commit} | API: ${apiV}`;
          }
          const rl = out.resource_load || {};
          if ($("opt-allow-multi-load")) $("opt-allow-multi-load").checked = !!rl.allow_multi_model_load;
          if ($("opt-enable-ram-swap")) $("opt-enable-ram-swap").checked = !!rl.enable_ram_swap;
          if ($("opt-max-loaded-mode")) $("opt-max-loaded-mode").value = rl.max_loaded_models != null ? "fixed" : "auto";
          if ($("opt-max-loaded-count") && rl.max_loaded_models != null) $("opt-max-loaded-count").value = String(rl.max_loaded_models);
          const ramModeVal = rl.ram_swap_budget_mode || (rl.ram_swap_budget_gb != null ? "fixed" : "auto");
          if ($("opt-ram-budget-mode")) $("opt-ram-budget-mode").value = ramModeVal;
          if ($("opt-ram-budget-offset-gb") && rl.ram_swap_budget_offset_gb != null) $("opt-ram-budget-offset-gb").value = String(rl.ram_swap_budget_offset_gb);
          if ($("opt-ram-budget-gb") && rl.ram_swap_budget_gb != null) $("opt-ram-budget-gb").value = String(rl.ram_swap_budget_gb);
          if ($("opt-ram-budget-effective")) {
            $("opt-ram-budget-effective").textContent = rl.ram_swap_effective_budget_gb != null
              ? `実効上限: ${rl.ram_swap_effective_budget_gb} GiB`
              : "";
          }
          if ($("opt-council-ram-warmup")) $("opt-council-ram-warmup").checked = rl.council_ram_warmup !== false;
          if (Array.isArray(out.backend_quant_catalog)) state.backendQuantCatalog = out.backend_quant_catalog;
          if (out.backend_quant_settings && typeof out.backend_quant_settings === "object") {
            state.backendQuantSettings = out.backend_quant_settings;
          }
          if (out.active_backend) {
            state.defaultBackend = out.active_backend;
            localStorage.setItem(STORAGE_KEY_DEFAULT_BACKEND, out.active_backend);
            const defSel = $("opt-default-backend");
            if (defSel && Array.from(defSel.options).some((o) => o.value === out.active_backend)) {
              defSel.value = out.active_backend;
              renderBackendModelsTable();
            }
          }
          updateLoadStrategyVisibility();
          if ($("opt-shared-models-dir")) $("opt-shared-models-dir").value = out.shared_models_dir || "";
          if ($("opt-ollama-models-dir")) {
            $("opt-ollama-models-dir").value = out.ollama_models_dir || "";
            if (out.ollama_detected_dir) {
              $("opt-ollama-models-dir").placeholder = `自動検出: ${out.ollama_detected_dir}`;
            }
          }
          const detBadge = $("opt-ollama-detect-badge");
          if (detBadge) {
            if (out.ollama_detected) {
              detBadge.textContent = "Ollama 検出済み";
              detBadge.className = "status-badge st-completed";
            } else {
              detBadge.textContent = "Ollama 未検出";
              detBadge.className = "status-badge st-queued";
            }
          }
          if ($("opt-llama-server-path")) {
            $("opt-llama-server-path").value = out.llama_server_path || "";
            if (out.llama_server_detected_path) {
              $("opt-llama-server-path").placeholder = `自動検出: ${out.llama_server_detected_path}`;
            } else {
              $("opt-llama-server-path").placeholder = "未検出（参照ボタンで llama.cpp フォルダを選択）";
            }
          }
          if ($("opt-llama-cpp-dll-dir")) {
            $("opt-llama-cpp-dll-dir").value = out.llama_cpp_dll_dir || "";
            if (out.llama_cpp_detected_dll_dir) {
              $("opt-llama-cpp-dll-dir").placeholder = `自動検出: ${out.llama_cpp_detected_dll_dir}`;
            }
          }
          if ($("opt-llama-cpp-port") && out.llama_cpp_port != null) $("opt-llama-cpp-port").value = String(out.llama_cpp_port);
          if ($("opt-llama-offload-mode") && out.llama_offload_mode) $("opt-llama-offload-mode").value = out.llama_offload_mode;
          if ($("opt-llama-cpp-ngl") && out.llama_cpp_ngl != null) $("opt-llama-cpp-ngl").value = String(out.llama_cpp_ngl);
          if ($("opt-llama-flash-attn")) $("opt-llama-flash-attn").checked = out.llama_flash_attn !== false;
          if ($("opt-llama-moe-cache-mode") && out.llama_moe_cache_mode) $("opt-llama-moe-cache-mode").value = out.llama_moe_cache_mode;
          if ($("opt-llama-moe-cache-mib") && out.llama_moe_cache_mib != null) $("opt-llama-moe-cache-mib").value = String(out.llama_moe_cache_mib);
          if ($("opt-default-num-ctx") && out.default_num_ctx != null) $("opt-default-num-ctx").value = String(out.default_num_ctx);
          if ($("opt-auto-ctx-expand")) $("opt-auto-ctx-expand").checked = out.auto_ctx_expand !== false;
          if ($("opt-llama-threads")) $("opt-llama-threads").value = out.llama_threads != null ? String(out.llama_threads) : "";
          updateLlamaOffloadVisibility();
          applyLlamaProbeResult(out.llama_server_detected_path || null, out.llama_cpp_detected_dll_dir || null, false);
          const llamaBadge = $("opt-llama-running-badge");
          if (llamaBadge) {
            if (out.llama_cpp_running_model) {
              llamaBadge.textContent = `稼働中: ${out.llama_cpp_running_model}`;
              llamaBadge.className = "status-badge st-completed";
            } else {
              llamaBadge.textContent = "待機中";
              llamaBadge.className = "status-badge vram-state-idle";
            }
          }
        } catch (e) {
          appendLog("err", `オプション取得失敗: ${e.message}`);
        }
      }

      async function runModelSync(dryRun) {
        const resEl = $("opt-sync-result");
        const sharedDir = ($("opt-shared-models-dir")?.value || "").trim();
        const ollamaDir = ($("opt-ollama-models-dir")?.value || "").trim();
        try {
          const out = await apiFetch("/api/models/sync", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              shared_models_dir: sharedDir || undefined,
              ollama_models_dir: ollamaDir || undefined,
              dry_run: dryRun,
            }),
          });
          const rep = out.report || {};
          const lines = [];
          if (!rep.ollama_detected) {
            lines.push("Ollama モデルディレクトリが見つかりません（共有フォルダ内の既存 .gguf はそのまま利用可能です）。");
          } else {
            if (rep.ollama_models_dir) {
              lines.push(`参照元 Ollama ルート: ${rep.ollama_models_dir}`);
            }
            lines.push(
              `[${rep.dry_run ? "Dry-run" : "実行結果"}] 作成${rep.dry_run ? "予定" : ""}=${rep.created_count} / 既存スキップ=${rep.skipped_count} / 重複タグ抑止=${rep.deduplicated_tags_count} / エラー=${rep.error_count}`
            );
            if (rep.created_count === 0 && rep.skipped_count === 0 && rep.error_count === 0) {
              lines.push("このフォルダ内に同期対象モデルが見つかりませんでした。別フォルダに保存している場合は「Ollama モデルルート」を指定してください。");
            }
            for (const it of (rep.items || [])) {
              lines.push(`  - [${it.status}] ${it.model} -> ${it.target_path}${it.message ? " (" + it.message + ")" : ""}`);
            }
          }
          if (rep.orphaned_files && rep.orphaned_files.length) {
            lines.push(`Ollama 側に存在しない共有済みファイル (${rep.orphaned_files.length} 件・自動削除しません):`);
            for (const f of rep.orphaned_files) lines.push(`  * ${f}`);
          }
          if (resEl) resEl.textContent = lines.join("\n");
          appendLog("info", `モデルハードリンク同期 (${dryRun ? "Dry-run" : "実行"}) が完了しました`);
          if (!dryRun) {
            await refreshModels();
            await loadModelCapabilities();
          }
        } catch (e) {
          if (resEl) resEl.textContent = `エラー: ${e.message}`;
          appendLog("err", `モデル同期失敗: ${e.message}`);
        }
      }

      async function pickFolderInto(inputId, title) {
        const input = $(inputId);
        try {
          const out = await apiFetch("/api/system/pick_folder", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              title,
              initial_dir: (input?.value || "").trim() || undefined,
            }),
          });
          if (!out.cancelled && out.path && input) {
            input.value = out.path;
            appendLog("info", `フォルダを選択しました: ${out.path}`);
          }
        } catch (e) {
          appendLog("err", `フォルダ選択に失敗: ${e.message}`);
        }
      }

      const autoSaveTimers = {};
      function setAutoSaveStatus(ok, label) {
        const badge = $("opt-autosave-status");
        if (!badge) return;
        const now = new Date();
        const hh = String(now.getHours()).padStart(2, "0");
        const mm = String(now.getMinutes()).padStart(2, "0");
        const ss = String(now.getSeconds()).padStart(2, "0");
        if (ok) {
          badge.textContent = `自動保存済み ✓ (${hh}:${mm}:${ss})${label ? " - " + label : ""}`;
          badge.className = "status-badge st-completed";
        } else {
          badge.textContent = `保存エラー: ${label || "入力値を確認してください"}`;
          badge.className = "status-badge st-failed";
        }
      }
      function debounceAutoSave(key, fn, delayMs = 600) {
        if (autoSaveTimers[key]) clearTimeout(autoSaveTimers[key]);
        autoSaveTimers[key] = setTimeout(() => {
          delete autoSaveTimers[key];
          fn();
        }, delayMs);
      }

      $("btn-opt-browse-shared")?.addEventListener("click", async () => {
        await pickFolderInto("opt-shared-models-dir", "共有モデルフォルダを選択してください（LM Studio / llama.cpp 参照先）");
        await saveSyncDirsOptions();
      });
      $("btn-opt-browse-ollama")?.addEventListener("click", async () => {
        await pickFolderInto("opt-ollama-models-dir", "Ollama モデルルートフォルダを選択してください");
        await saveSyncDirsOptions();
      });
      function applyLlamaProbeResult(binaryPath, dllDir, autoFillDll) {
        const adv = $("opt-llama-advanced-row");
        const info = $("opt-llama-detect-info");
        const dllInput = $("opt-llama-cpp-dll-dir");
        const hasInput = !!($("opt-llama-server-path")?.value || "").trim();
        state.llamaServerDetected = !!binaryPath;

        if (binaryPath) {
          if (adv) adv.style.display = "";
          if (dllInput && dllDir) {
            dllInput.placeholder = `自動検出: ${dllDir}`;
            if (autoFillDll && !dllInput.value.trim()) {
              dllInput.value = dllDir;
            }
          }
          if (info) {
            const dllSuffix = dllDir ? ` / DLL: ${dllDir}` : "";
            info.textContent = `検出済み: ${binaryPath}${dllSuffix}`;
            info.style.color = "#4ade80";
          }
        } else {
          if (adv) adv.style.display = "none";
          if (info) {
            if (hasInput) {
              info.textContent = "未検出: 指定フォルダ配下に llama-server.exe が見つかりません";
              info.style.color = "#f87171";
            } else {
              info.textContent = "未検出: llama.cpp フォルダを選択すると実行ファイルと DLL を自動検出します";
              info.style.color = "";
            }
          }
        }
      }

      async function probeLlamaCppSelection() {
        const path = ($("opt-llama-server-path")?.value || "").trim();
        const dll_dir = ($("opt-llama-cpp-dll-dir")?.value || "").trim();
        try {
          const out = await apiFetch("/api/system/probe_llama_cpp", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              path: path || undefined,
              dll_dir: dll_dir || undefined,
            }),
          });
          applyLlamaProbeResult(out.binary_path || null, out.dll_dir || null, true);
        } catch (e) {
          appendLog("err", `llama.cpp 検出チェックに失敗: ${e.message}`);
        }
      }

      async function saveLlamaOptions() {
        try {
          const moeMode = $("opt-llama-moe-cache-mode")?.value || "auto";
          const llamaPayload = {
            llama_server_path: $("opt-llama-server-path").value,
            llama_cpp_dll_dir: $("opt-llama-cpp-dll-dir").value,
            llama_cpp_port: Number($("opt-llama-cpp-port").value),
            llama_offload_mode: $("opt-llama-offload-mode").value,
            llama_cpp_ngl: Number($("opt-llama-cpp-ngl").value),
            llama_flash_attn: !!$("opt-llama-flash-attn")?.checked,
            llama_moe_cache_mode: moeMode,
          };
          if (moeMode === "manual") {
            llamaPayload.llama_moe_cache_mib = Number($("opt-llama-moe-cache-mib").value);
          }
          if ($("opt-default-num-ctx")) {
            llamaPayload.default_num_ctx = Number($("opt-default-num-ctx").value || 8192);
          }
          if ($("opt-auto-ctx-expand")) {
            llamaPayload.auto_ctx_expand = !!$("opt-auto-ctx-expand").checked;
          }
          if ($("opt-llama-threads")) {
            const rawTh = ($("opt-llama-threads").value || "").trim();
            llamaPayload.llama_threads = rawTh ? Number(rawTh) : 0;
          }
          await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(llamaPayload),
          });
          await loadLogOptions();
          await refreshModels();
          await loadModelCapabilities();
          setAutoSaveStatus(true, "llama.cpp設定");
          appendLog("info", "llama.cpp 自動起動設定を自動保存しました");
        } catch (e) {
          setAutoSaveStatus(false, e.message);
          appendLog("err", `llama.cpp 設定の保存に失敗: ${e.message}`);
        }
      }

      async function saveSyncDirsOptions() {
        try {
          await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              shared_models_dir: $("opt-shared-models-dir").value,
              ollama_models_dir: $("opt-ollama-models-dir").value,
            }),
          });
          await loadLogOptions();
          await refreshModels();
          await loadModelCapabilities();
          setAutoSaveStatus(true, "共有フォルダ設定");
          appendLog("info", "モデル共有フォルダ設定を自動保存しました");
        } catch (e) {
          setAutoSaveStatus(false, e.message);
          appendLog("err", `フォルダ設定の保存に失敗: ${e.message}`);
        }
      }

      $("opt-llama-server-path")?.addEventListener("change", async () => {
        await probeLlamaCppSelection();
        await saveLlamaOptions();
      });
      $("opt-llama-server-path")?.addEventListener("input", () =>
        debounceAutoSave("llama-path", async () => {
          await probeLlamaCppSelection();
          await saveLlamaOptions();
        })
      );
      $("btn-opt-browse-llama-bin")?.addEventListener("click", async () => {
        await pickFolderInto(
          "opt-llama-server-path",
          "llama.cpp フォルダを選択してください（配下から llama-server.exe と cudart DLL を自動検出します）"
        );
        await probeLlamaCppSelection();
        await saveLlamaOptions();
      });
      $("btn-opt-browse-llama-dll")?.addEventListener("click", async () => {
        await pickFolderInto("opt-llama-cpp-dll-dir", "CUDA ランタイム等の DLL フォルダを選択してください");
        await saveLlamaOptions();
      });
      $("opt-llama-cpp-dll-dir")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-cpp-dll-dir")?.addEventListener("input", () => debounceAutoSave("llama", saveLlamaOptions));
      $("opt-llama-cpp-port")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-cpp-port")?.addEventListener("input", () => debounceAutoSave("llama", saveLlamaOptions));
      $("opt-llama-cpp-ngl")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-cpp-ngl")?.addEventListener("input", () => debounceAutoSave("llama", saveLlamaOptions));
      $("opt-llama-flash-attn")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-moe-cache-mib")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-moe-cache-mib")?.addEventListener("input", () => debounceAutoSave("llama", saveLlamaOptions));
      $("opt-default-num-ctx")?.addEventListener("change", saveLlamaOptions);
      $("opt-auto-ctx-expand")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-threads")?.addEventListener("change", saveLlamaOptions);
      $("opt-llama-threads")?.addEventListener("input", () => debounceAutoSave("llama", saveLlamaOptions));
      $("opt-shared-models-dir")?.addEventListener("change", saveSyncDirsOptions);
      $("opt-shared-models-dir")?.addEventListener("input", () => debounceAutoSave("sync-dirs", saveSyncDirsOptions));
      $("opt-ollama-models-dir")?.addEventListener("change", saveSyncDirsOptions);
      $("opt-ollama-models-dir")?.addEventListener("input", () => debounceAutoSave("sync-dirs", saveSyncDirsOptions));
      $("btn-opt-sync-preview")?.addEventListener("click", () => runModelSync(true));
      $("btn-opt-sync-run")?.addEventListener("click", () => runModelSync(false));
      $("btn-opt-import-gguf")?.addEventListener("click", async () => {
        const btn = $("btn-opt-import-gguf");
        const stEl = $("opt-import-gguf-status");
        const regOllama = !!$("opt-import-gguf-ollama")?.checked;
        try {
          const picked = await apiFetch("/api/system/pick_file", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              title: "登録する GGUF モデルファイルを選択してください",
              initial_dir: ($("opt-shared-models-dir")?.value || "").trim() || undefined,
              filter: "GGUF モデル (*.gguf)|*.gguf|すべてのファイル (*.*)|*.*",
            }),
          });
          if (!picked || picked.cancelled || !picked.path) {
            return;
          }
          if (btn) btn.disabled = true;
          if (stEl) stEl.textContent = regOllama ? "登録中（GGUF配置 + Ollama作成）..." : "GGUF を登録中...";
          const out = await apiFetch("/api/models/import_gguf", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              source_path: picked.path,
              register_ollama: regOllama,
            }),
          });
          let msg = `登録完了: ${out.model} (${out.transfer_mode})`;
          if (out.ollama_registered) msg += ` / Ollama: ${out.ollama_registered}`;
          if (out.ollama_warning) msg += ` [警告: ${out.ollama_warning}]`;
          if (stEl) stEl.textContent = msg;
          appendLog("info", `GGUF モデルを登録しました: ${msg}`);
          await refreshModels(true);
          await loadModelCapabilities(true);
        } catch (e) {
          if (stEl) stEl.textContent = `登録失敗: ${e.message}`;
          appendLog("err", `GGUF 登録失敗: ${e.message}`);
        } finally {
          if (btn) btn.disabled = false;
        }
      });

      function updateLoadStrategyVisibility() {
        const activeBackend = $("opt-default-backend")?.value || state.defaultBackend || "ollama";
        const isLlama = activeBackend === "llama-cpp";
        const allowMulti = !!$("opt-allow-multi-load")?.checked;
        const enableRamSwap = !!$("opt-enable-ram-swap")?.checked;
        const multiDetail = $("opt-multi-load-detail");
        const ramRow = $("opt-ram-swap-row");
        const ramDetail = $("opt-ram-swap-detail");
        const mode = $("opt-max-loaded-mode")?.value || "auto";
        const countWrap = $("opt-max-loaded-count-wrap");
        const ramMode = $("opt-ram-budget-mode")?.value || "auto";
        const ramOffsetWrap = $("opt-ram-budget-offset-wrap");
        const ramGbWrap = $("opt-ram-budget-gb-wrap");
        if (multiDetail) multiDetail.style.display = allowMulti ? "inline-flex" : "none";
        if (countWrap) countWrap.style.display = (allowMulti && mode === "fixed") ? "" : "none";
        if (ramRow) ramRow.style.display = isLlama ? "" : "none";
        if (ramDetail) ramDetail.style.display = (isLlama && enableRamSwap) ? "inline-flex" : "none";
        if (ramOffsetWrap) ramOffsetWrap.style.display = (isLlama && enableRamSwap && ramMode === "auto_offset") ? "" : "none";
        if (ramGbWrap) ramGbWrap.style.display = (isLlama && enableRamSwap && ramMode === "fixed") ? "" : "none";
        renderBackendQuantControls(activeBackend);
      }

      function renderBackendQuantControls(backendName) {
        const box = $("opt-backend-quant-items");
        const noteEl = $("opt-backend-quant-note");
        if (!box) return;
        const catalog = Array.isArray(state.backendQuantCatalog) ? state.backendQuantCatalog : [];
        const settingsMap = (state.backendQuantSettings && typeof state.backendQuantSettings === "object")
          ? state.backendQuantSettings
          : {};
        const entry = catalog.find((c) => c.backend === backendName) || { backend: backendName, items: [], note: "" };
        const curValues = settingsMap[backendName] || {};
        box.innerHTML = "";
        if (!entry.items || entry.items.length === 0) {
          const span = document.createElement("span");
          span.className = "muted";
          span.textContent = "（このバックエンドではスーパーバイザー側の量子化指定項目はありません）";
          box.appendChild(span);
        } else {
          for (const item of entry.items) {
            const label = document.createElement("label");
            label.className = "muted";
            label.textContent = `${item.label}: `;
            const sel = document.createElement("select");
            sel.dataset.quantBackend = backendName;
            sel.dataset.quantKey = item.key;
            for (const optVal of (item.options || [])) {
              const op = document.createElement("option");
              op.value = optVal;
              op.textContent = optVal === item.default ? `${optVal}（既定）` : optVal;
              sel.appendChild(op);
            }
            const cur = curValues[item.key] || item.default;
            if (cur) sel.value = cur;
            sel.addEventListener("change", () => {
              if (!state.backendQuantSettings) state.backendQuantSettings = {};
              if (!state.backendQuantSettings[backendName]) state.backendQuantSettings[backendName] = {};
              state.backendQuantSettings[backendName][item.key] = sel.value;
              saveVramLoadOptions();
            });
            label.appendChild(sel);
            box.appendChild(label);
          }
        }
        if (noteEl) {
          const baseNote = "※ VRAM 複数ロードと RAM スワップは独立して設定できます。";
          noteEl.textContent = entry.note ? `${baseNote} ${entry.note}` : baseNote;
        }
      }

      function updateLlamaOffloadVisibility() {
        const om = $("opt-llama-offload-mode")?.value || "auto";
        const wrap = $("opt-llama-ngl-wrap");
        if (wrap) wrap.style.display = om === "manual" ? "" : "none";
        const moeMode = $("opt-llama-moe-cache-mode")?.value || "auto";
        const moeMibWrap = $("opt-llama-moe-cache-mib-wrap");
        if (moeMibWrap) moeMibWrap.style.display = moeMode === "manual" ? "" : "none";
      }

      function initResizableTable(tableId, storageKey) {
        const table = $(tableId);
        if (!table) return;
        const ths = Array.from(table.querySelectorAll("thead th"));
        const defaultWidths = ths.map((th) => th.style.width || "");
        try {
          const saved = JSON.parse(localStorage.getItem(storageKey) || "null");
          if (Array.isArray(saved) && saved.length === ths.length) {
            saved.forEach((w, i) => {
              if (Number(w) >= 48) ths[i].style.width = `${Number(w)}px`;
            });
          }
        } catch (_) {}

        ths.forEach((th, idx) => {
          if (idx === ths.length - 1) return;
          const handle = document.createElement("div");
          handle.className = "col-resizer";
          handle.title = "ドラッグで列幅変更 / ダブルクリックで自動調整へリセット";
          th.appendChild(handle);
          handle.addEventListener("dblclick", (ev) => {
            ev.preventDefault();
            ths.forEach((el, i) => {
              el.style.width = defaultWidths[i];
            });
            try {
              localStorage.removeItem(storageKey);
            } catch (_) {}
          });
          handle.addEventListener("mousedown", (ev) => {
            ev.preventDefault();
            const startX = ev.clientX;
            const startW = th.getBoundingClientRect().width;
            handle.classList.add("resizing");
            const onMove = (mEv) => {
              const nextW = Math.max(48, Math.round(startW + (mEv.clientX - startX)));
              th.style.width = `${nextW}px`;
            };
            const onUp = () => {
              handle.classList.remove("resizing");
              document.removeEventListener("mousemove", onMove);
              document.removeEventListener("mouseup", onUp);
              try {
                const widths = ths.map((el) => Math.round(el.getBoundingClientRect().width));
                localStorage.setItem(storageKey, JSON.stringify(widths));
              } catch (_) {}
            };
            document.addEventListener("mousemove", onMove);
            document.addEventListener("mouseup", onUp);
          });
        });
      }
      initResizableTable("opt-models-table", "supervisor_opt_models_col_widths_v1");

      async function saveVramLoadOptions() {
        const activeBackend = $("opt-default-backend")?.value || state.defaultBackend || "ollama";
        const allowMulti = !!$("opt-allow-multi-load")?.checked;
        const enableRamSwap = !!$("opt-enable-ram-swap")?.checked;
        const mode = $("opt-max-loaded-mode")?.value || "auto";
        const ramMode = $("opt-ram-budget-mode")?.value || "auto";
        const quantPayload = {};
        const quantSelects = document.querySelectorAll("#opt-backend-quant-items select[data-quant-key]");
        if (quantSelects.length > 0) {
          quantPayload[activeBackend] = {};
          quantSelects.forEach((sel) => {
            quantPayload[activeBackend][sel.dataset.quantKey] = sel.value;
          });
        }
        const payload = {
          allow_multi_model_load: allowMulti,
          enable_ram_swap: enableRamSwap,
          max_loaded_models_mode: mode,
          ram_swap_budget_mode: ramMode,
          council_ram_warmup: !!$("opt-council-ram-warmup")?.checked,
        };
        if (Object.keys(quantPayload).length > 0) {
          payload.backend_quant_settings = quantPayload;
        }
        if (mode === "fixed") payload.max_loaded_models = Number($("opt-max-loaded-count").value);
        if (ramMode === "auto_offset") payload.ram_swap_budget_offset_gb = Number($("opt-ram-budget-offset-gb")?.value || 0);
        if (ramMode === "fixed") payload.ram_swap_budget_gb = Number($("opt-ram-budget-gb").value);
        try {
          const out = await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(payload),
          });
          if ($("opt-ram-budget-effective") && out.resource_load?.ram_swap_effective_budget_gb != null) {
            $("opt-ram-budget-effective").textContent = `実効上限: ${out.resource_load.ram_swap_effective_budget_gb} GiB`;
          }
          if (out.backend_quant_settings && typeof out.backend_quant_settings === "object") {
            state.backendQuantSettings = out.backend_quant_settings;
          }
          const appliedQuant = JSON.stringify((out.backend_quant_settings || {})[activeBackend] || {});
          setAutoSaveStatus(true, "ロード・量子化設定");
          appendLog("info", `ロード・量子化設定を自動適用しました (${activeBackend}): multi=${out.resource_load?.allow_multi_model_load ? "ON" : "OFF"}, ram_swap=${out.resource_load?.enable_ram_swap ? "ON" : "OFF"}, quant=${appliedQuant}`);
          await refreshResources();
        } catch (e) {
          setAutoSaveStatus(false, e.message);
          appendLog("err", `ロード・量子化設定の適用に失敗: ${e.message}`);
        }
      }

      async function saveLimitsOptions() {
        const payload = {
          max_log_file_mb: Number($("opt-max-log-mb").value),
          max_job_exec_secs: Number($("opt-max-exec-secs").value),
          max_job_output_kib: Number($("opt-max-output-kib").value),
        };
        try {
          const out = await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(payload),
          });
          const opt = out.options || {};
          const lim = out.limits || {};
          setAutoSaveStatus(true, "実行・ログ上限");
          appendLog("info", `実行・ログ上限設定を自動適用しました (ログ=${opt.max_log_file_mb}MiB, 実行=${lim.max_job_exec_secs}s, 出力=${lim.max_job_output_kib}KiB)`);
        } catch (e) {
          setAutoSaveStatus(false, e.message);
          appendLog("err", `上限設定の適用に失敗: ${e.message}`);
        }
      }

      async function saveExperimentalRetryOptions() {
        const payload = {
          experimental_auto_retry_on_low_entropy: !!$("opt-exp-auto-retry")?.checked,
          experimental_auto_retry_max: Number($("opt-exp-auto-retry-max")?.value || 1),
        };
        try {
          const out = await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(payload),
          });
          const ro = out.retry_options || {};
          setAutoSaveStatus(true, "実験的リトライ設定");
          appendLog("info", `実験的自動リトライ設定を自動適用しました (有効=${ro.experimental_auto_retry_on_low_entropy}, 最大=${ro.experimental_auto_retry_max}回)`);
        } catch (e) {
          setAutoSaveStatus(false, e.message);
          appendLog("err", `実験的リトライ設定の適用に失敗: ${e.message}`);
        }
      }

      async function saveArbiterOptions() {
        const payload = {
          rescue_wait_ui_secs: Number($("opt-rescue-ui-secs").value),
          rescue_wait_agent_secs: Number($("opt-rescue-agent-secs").value),
          rescue_max_deferrals: Number($("opt-rescue-max-def").value),
          max_same_model_streak: Number($("opt-max-streak").value),
        };
        try {
          const out = await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(payload),
          });
          const a = out.arbiter || {};
          setAutoSaveStatus(true, "調停設定");
          appendLog("info", `調停・飢餓管理設定を自動適用しました (UI=${a.rescue_wait_ui_secs}s, Agent=${a.rescue_wait_agent_secs}s, 上限=${a.rescue_max_deferrals}件, 連続=${a.max_same_model_streak}件)`);
        } catch (e) {
          setAutoSaveStatus(false, e.message);
          appendLog("err", `調停設定の適用に失敗: ${e.message}`);
        }
      }

      $("opt-allow-multi-load")?.addEventListener("change", () => { updateLoadStrategyVisibility(); saveVramLoadOptions(); });
      $("opt-enable-ram-swap")?.addEventListener("change", () => { updateLoadStrategyVisibility(); saveVramLoadOptions(); });
      $("opt-max-loaded-mode")?.addEventListener("change", () => { updateLoadStrategyVisibility(); saveVramLoadOptions(); });
      $("opt-ram-budget-mode")?.addEventListener("change", () => { updateLoadStrategyVisibility(); saveVramLoadOptions(); });
      $("opt-council-ram-warmup")?.addEventListener("change", saveVramLoadOptions);
      $("opt-max-loaded-count")?.addEventListener("change", saveVramLoadOptions);
      $("opt-max-loaded-count")?.addEventListener("input", () => debounceAutoSave("vram-load", saveVramLoadOptions));
      $("opt-ram-budget-offset-gb")?.addEventListener("change", saveVramLoadOptions);
      $("opt-ram-budget-offset-gb")?.addEventListener("input", () => debounceAutoSave("vram-load", saveVramLoadOptions));
      $("opt-ram-budget-gb")?.addEventListener("change", saveVramLoadOptions);
      $("opt-ram-budget-gb")?.addEventListener("input", () => debounceAutoSave("vram-load", saveVramLoadOptions));

      $("opt-llama-offload-mode")?.addEventListener("change", () => { updateLlamaOffloadVisibility(); saveLlamaOptions(); });
      $("opt-llama-moe-cache-mode")?.addEventListener("change", () => { updateLlamaOffloadVisibility(); saveLlamaOptions(); });

      $("opt-exp-auto-retry")?.addEventListener("change", saveExperimentalRetryOptions);
      $("opt-exp-auto-retry-max")?.addEventListener("change", saveExperimentalRetryOptions);
      $("opt-exp-auto-retry-max")?.addEventListener("input", () => debounceAutoSave("exp-retry", saveExperimentalRetryOptions));

      for (const id of ["opt-max-log-mb", "opt-max-exec-secs", "opt-max-output-kib"]) {
        $(id)?.addEventListener("change", saveLimitsOptions);
        $(id)?.addEventListener("input", () => debounceAutoSave("limits", saveLimitsOptions));
      }
      for (const id of ["opt-rescue-ui-secs", "opt-rescue-agent-secs", "opt-rescue-max-def", "opt-max-streak"]) {
        $(id)?.addEventListener("change", saveArbiterOptions);
        $(id)?.addEventListener("input", () => debounceAutoSave("arbiter", saveArbiterOptions));
      }

      async function saveLogOptions() {
        try {
          const out = await apiFetch("/api/options", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              record_transcript: $("opt-record-transcript").checked,
              privacy_mask_record: $("opt-privacy-record").checked,
              privacy_mask_export: $("opt-privacy-export").checked,
            }),
          });
          const opt = out.options || {};
          setAutoSaveStatus(true, "ログ設定");
          appendLog(
            "info",
            `ログ設定を更新しました: transcript=${opt.record_transcript ? "ON" : "OFF"} / 記録保護=${opt.privacy_mask_record ? "ON" : "OFF"} / 出力保護=${opt.privacy_mask_export ? "ON" : "OFF"}`
          );
        } catch (e) {
          appendLog("err", `オプション更新失敗: ${e.message}`);
        }
      }

      $("opt-record-transcript").addEventListener("change", saveLogOptions);
      $("opt-privacy-record").addEventListener("change", saveLogOptions);
      $("opt-privacy-export").addEventListener("change", saveLogOptions);
      $("tab-options").addEventListener("click", () => loadLogOptions());

      function maskTextForExport(s) {
        return String(s || "")
          .replace(/(Bearer\s+)[^\s"',;&)]+/gi, "$1[REDACTED]")
          .replace(/sk-[A-Za-z0-9_-]{8,}/g, "[REDACTED]")
          .replace(/((?:api_key|apikey|password|secret)=)[^\s"',;&)]+/gi, "$1[REDACTED]");
      }

      function triggerDownloadText(filename, text, mime) {
        const blob = new Blob([text], { type: mime || "text/plain;charset=utf-8" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = filename;
        document.body.appendChild(a);
        a.click();
        a.remove();
        setTimeout(() => URL.revokeObjectURL(url), 1000);
      }

      function csvEscape(v) {
        if (v == null) return "";
        let s = typeof v === "object" ? JSON.stringify(v) : String(v);
        // CSV 数式インジェクション対策（先頭 =, +, -, @ および先頭タブ・改行を中和）
        if (/^[\t\r\n]*[=+\-@]/.test(s) || /^[\t\r\n]/.test(s)) {
          s = "'" + s;
        }
        if (/[",\r\n]/.test(s)) {
          return `"${s.replace(/"/g, '""')}"`;
        }
        return s;
      }

      function formatLogRows(rows, format) {
        if (format === "json") {
          return { text: JSON.stringify(rows, null, 2) + "\n", ext: "json", mime: "application/json;charset=utf-8" };
        }
        if (format === "csv") {
          const cols = [];
          const seen = new Set();
          for (const r of rows) {
            if (r && typeof r === "object") {
              for (const k of Object.keys(r)) {
                if (!seen.has(k)) {
                  seen.add(k);
                  cols.push(k);
                }
              }
            }
          }
          const lines = [cols.map(csvEscape).join(",")];
          for (const r of rows) {
            lines.push(cols.map((c) => csvEscape(r ? r[c] : "")).join(","));
          }
          return { text: lines.join("\n") + "\n", ext: "csv", mime: "text/csv;charset=utf-8" };
        }
        if (format === "txt") {
          const blocks = rows.map((r, i) => {
            if (!r || typeof r !== "object") return String(r ?? "");
            const header = `--- #${i + 1} ${r.event_type || r.level || r.status || ""} (${r.ts || r.timestamp_secs || "-"}) ---`;
            const body = Object.entries(r).map(([k, v]) => `${k}: ${typeof v === "object" ? JSON.stringify(v) : v}`).join("\n");
            return `${header}\n${body}`;
          });
          return { text: blocks.join("\n\n") + (blocks.length ? "\n" : ""), ext: "txt", mime: "text/plain;charset=utf-8" };
        }
        // 既定: jsonl
        return {
          text: rows.map((r) => JSON.stringify(r)).join("\n") + (rows.length ? "\n" : ""),
          ext: "jsonl",
          mime: "application/x-ndjson;charset=utf-8",
        };
      }

      function getSelectedExportFormat() {
        const sel = $("opt-export-format");
        const val = sel ? sel.value : "jsonl";
        return ["jsonl", "json", "csv", "txt"].includes(val) ? val : "jsonl";
      }

      const savedExportFmt = localStorage.getItem(STORAGE_KEY_EXPORT_FORMAT);
      if (savedExportFmt && ["jsonl", "json", "csv", "txt"].includes(savedExportFmt)) {
        $("opt-export-format").value = savedExportFmt;
      }
      $("opt-export-format").addEventListener("change", () => {
        localStorage.setItem(STORAGE_KEY_EXPORT_FORMAT, getSelectedExportFormat());
        appendLog("info", `ログ出力形式を ${getSelectedExportFormat().toUpperCase()} に変更しました`);
      });

      const showMetersCheckbox = $("opt-show-meters");
      const applyMetersVisibility = (on) => {
        $("tps-meter-card").classList.toggle("hidden", !on);
        $("vram-meter-card").classList.toggle("hidden", !on);
        syncChartCanvasWidths();
        redrawAllCharts();
      };
      const savedShowMeters = localStorage.getItem(STORAGE_KEY_SHOW_METERS) === "true";
      showMetersCheckbox.checked = savedShowMeters;
      applyMetersVisibility(savedShowMeters);
      showMetersCheckbox.addEventListener("change", () => {
        const on = showMetersCheckbox.checked;
        localStorage.setItem(STORAGE_KEY_SHOW_METERS, on ? "true" : "false");
        applyMetersVisibility(on);
        appendLog("info", `テレメトリメーター UI を ${on ? "表示" : "非表示"} に変更しました`);
      });

      $("btn-opt-export-event-log").addEventListener("click", () => {
        const privacy = $("opt-privacy-export").checked;
        const fmt = getSelectedExportFormat();
        const rows = state.logs.map((l) => ({
          ts: l.ts,
          level: l.level,
          message: privacy ? maskTextForExport(l.msg) : l.msg,
        }));
        const formatted = formatLogRows(rows, fmt);
        const name = `${privacy ? "event_log_masked" : "event_log"}.${formatted.ext}`;
        triggerDownloadText(name, formatted.text, formatted.mime);
        appendLog("info", `ライブイベントログを保存しました: ${name} (${fmt.toUpperCase()})`);
      });

      async function downloadServerLog(scope) {
        const privacy = $("opt-privacy-export").checked;
        const fmt = getSelectedExportFormat();
        try {
          const res = await fetch(`/api/logs/export?scope=${encodeURIComponent(scope)}&privacy=${privacy ? "true" : "false"}`);
          if (!res.ok) {
            const err = await res.json().catch(() => ({}));
            throw new Error(err.error || `HTTP ${res.status}`);
          }
          const rawText = await res.text();
          const rows = rawText
            .split(/\r?\n/)
            .map((l) => l.trim())
            .filter(Boolean)
            .map((l) => {
              try { return JSON.parse(l); } catch { return { raw: l }; }
            });
          const formatted = formatLogRows(rows, fmt);
          const base = scope === "transcript"
            ? (privacy ? "transcript_masked" : "transcript")
            : (privacy ? "journal_masked" : "journal");
          const filename = `${base}.${formatted.ext}`;
          triggerDownloadText(filename, formatted.text, formatted.mime);
          appendLog("info", `ログを保存しました: ${filename} (format=${fmt.toUpperCase()}, privacy=${privacy ? "ON" : "OFF"})`);
        } catch (e) {
          appendLog("err", `ログ保存失敗 (${scope}): ${e.message}`);
        }
      }

      $("btn-opt-export-journal").addEventListener("click", () => downloadServerLog("journal"));
      $("btn-opt-export-transcript").addEventListener("click", () => downloadServerLog("transcript"));

      $("btn-opt-reset-journal").addEventListener("click", async () => {
        if (!confirm("ジャーナルファイル (data/jobs/journal.jsonl) を空にリセットしますか？この操作は元に戻せません。")) return;
        try {
          await apiFetch("/api/logs/reset", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ scope: "journal" }),
          });
          appendLog("warn", "ジャーナルファイル (data/jobs/journal.jsonl) をリセットしました");
        } catch (e) {
          appendLog("err", `ジャーナルリセット失敗: ${e.message}`);
        }
      });
      $("btn-opt-reset-transcript").addEventListener("click", async () => {
        if (!confirm("詳細トランスクリプト (data/jobs/transcript.jsonl) を空にリセットしますか？この操作は元に戻せません。")) return;
        try {
          await apiFetch("/api/logs/reset", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ scope: "transcript" }),
          });
          appendLog("warn", "詳細トランスクリプト (data/jobs/transcript.jsonl) をリセットしました");
        } catch (e) {
          appendLog("err", `トランスクリプトリセット失敗: ${e.message}`);
        }
      });

      initResizableTables();
      initJobsHeightResizer();
      initPanelLayoutControls();
      initChartLayoutControls();
      connectWs();
      loadLogOptions();
      restartMonitorTimer();
      // ジョブ実行中は経過時間を 200ms 間隔でライブカウントアップ
      setInterval(() => {
        if (state.activeTelemetryWid && state.activeTelemetryStartedAt != null) {
          const sec = Math.max(0, (Date.now() - state.activeTelemetryStartedAt) / 1000);
          $("kpi-elapsed").textContent = `${sec.toFixed(1)} s`;
        }
      }, 200);
    })();
