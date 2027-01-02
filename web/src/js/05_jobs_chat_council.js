      function renderJobs() {
        const list = Array.from(state.jobs.values()).reverse();
        $("jobs-count-badge").textContent = `${list.length} 件`;
        const tbody = $("jobs-body");
        if (!list.length) {
          tbody.innerHTML = '<tr><td colspan="6" class="muted">ジョブはまだありません</td></tr>';
          return;
        }
        tbody.innerHTML = list.map((j) => {
          const st = j.status || "unknown";
          const ph = ["queued", "preparing", "running"].includes(st)
            ? (state.jobPhases.get(j.working_id) || { key: st, label: st })
            : { key: st, label: st };
          const canCancel = ["queued", "preparing", "running"].includes(st);
          const ttft = j.ttft_ms != null ? `${j.ttft_ms}ms` : "-";
          const tps = j.tokens_per_sec != null ? `${Number(j.tokens_per_sec).toFixed(1)} t/s` : "-";
          const outTok = j.output_tokens != null ? `${j.output_tokens} tok` : "-";
          const text = j.error ? `ERROR: ${j.error}` : (j.result ?? state.liveText.get(j.working_id) ?? "");
          return `
            <tr>
              <td class="mono cell-ellipsis" title="${esc(j.working_id)}">${esc(j.working_id)}</td>
              <td><span class="status-badge st-${esc(ph.key)}">${esc(ph.label)}</span></td>
              <td class="mono cell-ellipsis" title="${esc(j.model || "-")} / Lv.${esc(j.depth ?? "-")}">${esc(j.model || "-")} / Lv.${esc(j.depth ?? "-")}</td>
              <td class="mono cell-ellipsis">${esc(ttft)} / ${esc(tps)} / ${esc(outTok)}</td>
              <td><div class="result-preview">${esc(text)}</div></td>
              <td>${canCancel ? `<button class="danger small" data-cancel="${esc(j.working_id)}">キャンセル</button>` : "-"}</td>
            </tr>
          `;
        }).join("");
        tbody.querySelectorAll("button[data-cancel]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const wid = btn.getAttribute("data-cancel");
            if (!confirm(`ジョブ (${wid}) をキャンセルしますか？`)) {
              return;
            }
            try {
              await apiFetch(`/api/jobs/${encodeURIComponent(wid)}/cancel`, { method: "POST" });
              appendLog("warn", `キャンセル要求を送信しました: ${shortId(wid)}`);
              await refreshJobs();
            } catch (e) {
              appendLog("err", `キャンセル失敗: ${e.message}`);
            }
          });
        });
      }

      async function refreshResources() {
        if (state.pollingResources) return;
        state.pollingResources = true;
        try {
          const d = await apiFetch("/api/resources");
          renderResources(d.resources);
        } finally {
          state.pollingResources = false;
        }
      }
      async function refreshQueue() {
        if (state.pollingQueue) return;
        state.pollingQueue = true;
        try {
          const d = await apiFetch("/api/queue");
          renderQueue(d.queue);
        } finally {
          state.pollingQueue = false;
        }
      }
      async function refreshJobs() {
        const d = await apiFetch("/api/jobs");
        state.jobs.clear();
        for (const j of (d.jobs || [])) {
          state.jobs.set(j.working_id, j);
        }
        renderJobs();
      }
      async function refreshModels(force = false) {
        const d = await apiFetch(force ? "/api/models?refresh=1" : "/api/models");
        renderBackendSelectors(d.backends);
      }
      async function refreshAll() {
        try {
          await Promise.all([refreshResources(), refreshModels(), refreshQueue(), refreshJobs(), loadModelCapabilities()]);
        } catch (e) {
          appendLog("err", `状態取得エラー: ${e.message}`);
        }
      }

      function connectWs() {
        const proto = location.protocol === "https:" ? "wss:" : "ws:";
        const ws = new WebSocket(`${proto}//${location.host}/ws`);

        ws.onopen = () => {
          $("ws-dot").className = "dot ok";
          $("ws-status").textContent = "WebSocket 接続中";
          appendLog("info", "WebSocket (/ws) に接続しました");
          refreshAll();
        };

        ws.onmessage = (ev) => {
          let data;
          try { data = JSON.parse(ev.data); } catch { return; }

          if (data.event_type === "snapshot") {
            state.jobs.clear();
            for (const j of (data.jobs || [])) state.jobs.set(j.working_id, j);
            renderJobs();
            return;
          }
          if (data.event_type === "queue_updated" && data.payload) {
            renderQueue(data.payload);
            return;
          }
          if (data.event_type === "resource_status" && data.payload) {
            renderResources(data.payload);
            return;
          }
          if (data.event_type === "council" && data.payload) {
            handleCouncilWsEvent(data.working_id, data.payload);
            return;
          }

          const wid = data.working_id;
          if (wid) {
            const cur = state.jobs.get(wid) || { working_id: wid, model: data.model, depth: data.depth };
            cur.status = data.status || cur.status;
            if (data.ttft_ms != null) cur.ttft_ms = data.ttft_ms;
            if (data.tokens_per_sec != null) cur.tokens_per_sec = data.tokens_per_sec;
            if (data.output_tokens != null) cur.output_tokens = data.output_tokens;
            if (data.error) cur.error = data.error;
            state.jobs.set(wid, cur);

            if (data.event_type === "preparing") {
              state.uiPreparing = true;
              if (state.latestVramBreakdown) {
                state.latestVramBreakdown.activity = "loading";
              }
              refreshResources().catch(() => {});
            } else if (["thinking", "chunk", "completed", "truncated", "failed", "cancelled"].includes(data.event_type)) {
              if (state.uiPreparing) {
                state.uiPreparing = false;
                if (state.latestVramBreakdown && state.latestVramBreakdown.activity === "loading") {
                  state.latestVramBreakdown.activity = "idle";
                }
                refreshResources().catch(() => {});
              }
            }
            if (data.event_type === "thinking" && data.thinking_delta) {
              updateTelemetryKpi(data);
              updateChatFromEvent(data);
              updateCouncilTurnFromEvent(data);
              renderJobs();
              return;
            }
            if (data.event_type === "chunk" && data.delta) {
              state.liveText.set(wid, (state.liveText.get(wid) || "") + data.delta);
              updateTelemetryKpi(data);
              updateChatFromEvent(data);
              updateCouncilTurnFromEvent(data);
              renderJobs();
              return;
            }
            updateTelemetryKpi(data);
            updateChatFromEvent(data);
            updateCouncilTurnFromEvent(data);
            if (data.event_type === "tool_call") {
              appendLog("info", `Tool Calling [${shortId(wid)}] iter=${data.tool_iteration} tool=${data.active_tool}`);
            } else if (data.event_type === "warning") {
              const warnText = String(data.warning || "");
              appendLog("warn", `警告 [${shortId(wid)}]: ${warnText}`);
              const isStallErr = warnText.startsWith("stall_error_candidate:");
              const isLowEntropy = warnText.startsWith("low_entropy_warning:");
              showToast({
                level: isStallErr ? "err" : "warn",
                title: isStallErr ? "エラー候補（ハング）" : (isLowEntropy ? "警告（低エントロピー検知）" : "警告"),
                message: warnText,
                workingId: wid,
                retryable: !!(wid && (isStallErr || isLowEntropy)),
              });
            } else if (data.event_type === "failed") {
              const errText = String(data.error || "");
              appendLog("err", `失敗 [${shortId(wid)}]: ${errText}`);
              showToast({
                level: "err",
                title: "エラー（ジョブ失敗）",
                message: errText,
                workingId: wid,
                retryable: !!wid,
              });
            } else {
              appendLog("info", `ジョブ [${shortId(wid)}] -> ${data.event_type} (${data.status})`);
            }
            if (["completed", "truncated", "failed", "cancelled"].includes(data.event_type)) {
              refreshJobs().catch(() => {});
              refreshResources().catch(() => {});
              refreshQueue().catch(() => {});
            } else {
              renderJobs();
              if (["queued", "preparing", "started"].includes(data.event_type)) {
                refreshQueue().catch(() => {});
              }
            }
          }
        };

        ws.onclose = () => {
          $("ws-dot").className = "dot err";
          $("ws-status").textContent = "切断（再接続待機中...）";
          setTimeout(connectWs, 2000);
        };
      }

      function ensureThinkingDetails(bubbleEl, thinkKey, thinkingText) {
        let details = bubbleEl.querySelector("details.chat-thinking");
        if (!thinkingText) {
          if (details) details.remove();
          return;
        }
        if (!details) {
          details = document.createElement("details");
          details.className = "chat-thinking";
          details.setAttribute("data-think-key", thinkKey);
          if (state.openThinkingKeys.has(thinkKey)) {
            details.open = true;
          }
          const summary = document.createElement("summary");
          summary.className = "thinking-summary";
          const body = document.createElement("div");
          body.className = "thinking-body";
          details.appendChild(summary);
          details.appendChild(body);
          details.addEventListener("toggle", () => {
            if (details.open) state.openThinkingKeys.add(thinkKey);
            else state.openThinkingKeys.delete(thinkKey);
          });
          const bodyEl = bubbleEl.querySelector(".bubble-body");
          bubbleEl.insertBefore(details, bodyEl);
        }
        const summaryEl = details.querySelector(".thinking-summary");
        const thinkBodyEl = details.querySelector(".thinking-body");
        if (summaryEl) summaryEl.textContent = `思考過程を表示 (${thinkingText.length} 文字)`;
        if (thinkBodyEl) thinkBodyEl.textContent = thinkingText;
      }

      function renderChat() {
        const box = $("chat-messages");
        const wasNearBottom = (box.scrollHeight - box.scrollTop - box.clientHeight) < 60;
        if (!state.chatMessages.length) {
          box.innerHTML = '<div class="muted" data-placeholder="1">メッセージを入力して送信すると、リアルタイムストリーミングで応答が表示されます。</div>';
          return;
        }
        const placeholder = box.querySelector('[data-placeholder="1"]');
        if (placeholder) placeholder.remove();

        // 既存ノードを破棄せず差分更新（生成中でも <details> のクリック開閉が途切れない）
        state.chatMessages.forEach((m, idx) => {
          let el = box.querySelector(`[data-chat-idx="${idx}"]`);
          if (m.role === "user") {
            if (!el) {
              el = document.createElement("div");
              el.className = "chat-bubble chat-user";
              el.setAttribute("data-chat-idx", String(idx));
              box.appendChild(el);
            }
            if (el.textContent !== m.text) el.textContent = m.text;
            return;
          }

          if (!el) {
            el = document.createElement("div");
            el.className = "chat-bubble chat-assistant";
            el.setAttribute("data-chat-idx", String(idx));
            el.innerHTML = `
              <div class="chat-meta">
                <span class="status-badge"></span>
                <span class="mono meta-model"></span>
                <span class="mono meta-metrics"></span>
                <span class="meta-continue"></span>
              </div>
              <div class="bubble-body"></div>
            `;
            box.appendChild(el);
          }

          const st = m.status || "queued";
          const phaseLabel = m.phaseLabel || st;
          const badge = el.querySelector(".status-badge");
          badge.className = `status-badge st-${st}`;
          badge.textContent = phaseLabel;

          el.querySelector(".meta-model").textContent = `${m.model || "-"} / Lv.${m.depth ?? "-"}`;
          const ttft = m.ttft_ms != null ? `TTFT ${m.ttft_ms}ms` : "";
          const tps = m.tokens_per_sec != null ? `${Number(m.tokens_per_sec).toFixed(1)} t/s` : "";
          el.querySelector(".meta-metrics").textContent = [ttft, tps].filter(Boolean).join(" / ");

          const contWrap = el.querySelector(".meta-continue");
          if (st === "truncated" && !contWrap.querySelector("button")) {
            const btn = document.createElement("button");
            btn.type = "button";
            btn.className = "small";
            btn.textContent = "続きを生成";
            btn.addEventListener("click", () => continueChatJob(m.working_id));
            contWrap.appendChild(btn);
          } else if (st !== "truncated" && contWrap.firstChild) {
            contWrap.innerHTML = "";
          }

          ensureThinkingDetails(el, `chat:${m.working_id}`, m.thinking);

          const bodyText = m.error
            ? `ERROR: ${m.error}`
            : (m.text || (st === "queued" || st === "preparing" ? "処理開始を待機中..." : (m.thinking ? "思考中..." : "")));
          el.querySelector(".bubble-body").textContent = bodyText;
        });

        if (wasNearBottom) {
          box.scrollTop = box.scrollHeight;
        }
      }

      function updateChatFromEvent(ev) {
        const wid = ev.working_id;
        if (!wid) return;
        const msg = state.chatMessages.find((m) => m.role === "assistant" && m.working_id === wid);
        if (!msg) return;
        if (ev.status) msg.status = ev.status;
        msg.phaseLabel = describeJobPhase(ev);
        if (ev.ttft_ms != null) msg.ttft_ms = ev.ttft_ms;
        if (ev.tokens_per_sec != null) msg.tokens_per_sec = ev.tokens_per_sec;
        if (ev.thinking_delta) msg.thinking = (msg.thinking || "") + ev.thinking_delta;
        if (ev.delta) msg.text = (msg.text || "") + ev.delta;
        if (ev.error) msg.error = ev.error;
        if (["completed", "truncated", "failed", "cancelled"].includes(ev.event_type) && state.activeChatWid === wid) {
          state.activeChatWid = null;
          $("btn-chat-stop").disabled = true;
        }
        renderChat();
      }

      async function submitChatJob(prompt, continueFrom) {
        const backend = $("chat-backend").value || undefined;
        const model = $("chat-model").value || undefined;
        const depth = Number($("chat-depth").value);
        const maxTokRaw = $("chat-max-tokens").value.trim();
        const max_tokens = maxTokRaw ? Number(maxTokRaw) : undefined;
        const numCtxRaw = $("chat-num-ctx").value.trim();
        const num_ctx = numCtxRaw ? Number(numCtxRaw) : undefined;
        const auto_continue = $("chat-auto-continue").checked;

        // 通常の会話送信時は直前までの完了済み発言（最大 40 ターン）を履歴として送信する
        const history = !continueFrom
          ? state.chatMessages
              .filter((m) => (m.role === "user" || m.role === "assistant") && typeof m.text === "string" && m.text.trim().length > 0)
              .slice(-40)
              .map((m) => ({ role: m.role, content: m.text }))
          : undefined;

        if (!continueFrom) {
          state.chatMessages.push({ role: "user", text: prompt });
        }
        const out = await apiFetch("/api/jobs", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-ui-session-id": state.uiSessionId,
          },
          body: JSON.stringify({
            caller: "ui-chat",
            backend,
            model,
            depth,
            prompt,
            max_tokens,
            num_ctx,
            continue_from: continueFrom || undefined,
            auto_continue,
            history,
          }),
        });
        state.activeChatWid = out.working_id;
        $("btn-chat-stop").disabled = false;
        state.chatMessages.push({
          role: "assistant",
          working_id: out.working_id,
          status: "queued",
          model: backend && model ? `${backend}:${model}` : (model || "-"),
          depth,
          thinking: "",
          text: "",
        });
        renderChat();
      }

      async function continueChatJob(sourceWid) {
        if (!sourceWid) return;
        try {
          await submitChatJob("直前の続きから重複なく生成を続けてください。", sourceWid);
        } catch (e) {
          appendLog("err", `続き生成に失敗: ${e.message}`);
        }
      }

      function switchTab(activeId) {
        const tabs = [
          ["tab-monitor", "view-monitor"],
          ["tab-chat", "view-chat"],
          ["tab-council", "view-council"],
          ["tab-options", "view-options"],
        ];
        for (const [tId, vId] of tabs) {
          if (tId === activeId) {
            $(tId).classList.add("active");
            $(vId).classList.remove("hidden");
          } else {
            $(tId).classList.remove("active");
            $(vId).classList.add("hidden");
          }
        }
      }

      $("tab-monitor").addEventListener("click", () => switchTab("tab-monitor"));
      $("tab-chat").addEventListener("click", () => switchTab("tab-chat"));
      $("tab-council").addEventListener("click", () => switchTab("tab-council"));
      $("tab-options").addEventListener("click", () => switchTab("tab-options"));

      function renderCouncilParticipants() {
        const tbody = $("council-participants-body");
        if (!state.councilParticipants.length) {
          tbody.innerHTML = '<tr><td colspan="4" class="muted">参加モデルを 2 つ以上追加してください</td></tr>';
          return;
        }
        tbody.innerHTML = state.councilParticipants.map((p, idx) => `
          <tr>
            <td class="mono">${esc(p.model)}</td>
            <td>${esc(p.role)}</td>
            <td class="mono">Lv.${esc(p.depth)}</td>
            <td><button type="button" class="danger small" data-rm-p="${idx}">削除</button></td>
          </tr>
        `).join("");
        tbody.querySelectorAll("button[data-rm-p]").forEach((btn) => {
          btn.addEventListener("click", () => {
            state.councilParticipants.splice(Number(btn.getAttribute("data-rm-p")), 1);
            renderCouncilParticipants();
          });
        });
      }

      function renderCouncilTimeline() {
        const box = $("council-timeline");
        const wasNearBottom = (box.scrollHeight - box.scrollTop - box.clientHeight) < 60;
        if (!state.councilTurns.length) {
          box.innerHTML = '<div class="muted" data-placeholder="1">発言ログはまだありません。</div>';
          return;
        }
        const placeholder = box.querySelector('[data-placeholder="1"]');
        if (placeholder) placeholder.remove();

        // 既存ターンノードを破棄せず差分更新（生成中でも <details> の開閉が途切れない）
        state.councilTurns.forEach((t, idx) => {
          const turnKey = t.child_working_id || `${t.round}-${t.turn_index}-${idx}`;
          let el = box.querySelector(`[data-turn-idx="${idx}"]`);
          if (!el) {
            el = document.createElement("div");
            el.className = "chat-bubble chat-assistant";
            el.setAttribute("data-turn-idx", String(idx));
            el.innerHTML = `
              <div class="chat-meta">
                <span class="status-badge"></span>
                <span class="mono meta-round"></span>
                <span class="meta-speaker"></span>
              </div>
              <div class="bubble-body"></div>
            `;
            box.appendChild(el);
          }

          const st = t.status || "completed";
          const phaseText = t.phaseLabel ? ` · ${t.phaseLabel}` : "";
          const badge = el.querySelector(".status-badge");
          badge.className = `status-badge st-${st}`;
          badge.textContent = `${t.kind}${phaseText}`;
          el.querySelector(".meta-round").textContent = `R${t.round} / #${t.turn_index}`;
          el.querySelector(".meta-speaker").textContent = `${t.role} (${t.speaker_model})`;

          ensureThinkingDetails(el, `council:${turnKey}`, t.thinking);

          const bodyText = t.content || (t.thinking ? "思考中..." : "生成待機中...");
          el.querySelector(".bubble-body").textContent = bodyText;
        });

        if (wasNearBottom) {
          box.scrollTop = box.scrollHeight;
        }
      }

      function updateCouncilTurnFromEvent(ev) {
        const wid = ev.working_id;
        if (!wid) return;
        const turn = state.councilTurns.find((t) => t.child_working_id === wid);
        if (!turn) return;
        if (ev.status) turn.status = ev.status;
        turn.phaseLabel = describeJobPhase(ev);
        if (ev.thinking_delta) turn.thinking = (turn.thinking || "") + ev.thinking_delta;
        if (ev.delta) turn.content = (turn.content || "") + ev.delta;
        renderCouncilTimeline();
      }

      function renderVotesTable(title, votes) {
        if (!votes || !votes.length) return "";
        const rows = votes.map((v) => `
          <tr>
            <td class="mono">${esc(v.model)}</td>
            <td>${esc(v.role)}</td>
            <td><span class="status-badge">${esc(v.vote)}</span></td>
            <td>${esc(v.reason)}</td>
            <td>${esc(v.condition || "-")}</td>
          </tr>
        `).join("");
        return `
          <div style="margin-top:8px;">
            <div class="muted" style="margin-bottom:4px;">${esc(title)}</div>
            <table>
              <thead><tr><th>モデル</th><th>役割</th><th>投票</th><th>理由</th><th>条件</th></tr></thead>
              <tbody>${rows}</tbody>
            </table>
          </div>
        `;
      }

      function renderCouncilReport(report) {
        if (!report) return;
        $("council-status-badge").textContent = report.status || "-";
        $("council-consensus-badge").textContent = `結論状態: ${report.consensus || "-"}`;
        const condHtml = (report.conditions && report.conditions.length)
          ? `<div style="margin-top:6px;"><strong>条件一覧:</strong><ul>${report.conditions.map((c) => `<li>${esc(c)}</li>`).join("")}</ul></div>`
          : "";
        const chairHtml = report.chair_proposal
          ? `<div style="margin-top:6px;"><strong>議長統合案:</strong><div class="chat-bubble chat-assistant">${esc(report.chair_proposal)}</div></div>`
          : "";
        const noteHtml = report.revote_note
          ? `<div class="log-warn" style="margin-top:4px;">※ ${esc(report.revote_note)}</div>`
          : "";
        $("council-conclusion-box").innerHTML = `
          <div><strong>最終結論:</strong> ${esc(report.final_conclusion || report.summary || "-")}</div>
          ${condHtml}${chairHtml}${noteHtml}
        `;
        $("council-votes-area").innerHTML =
          renderVotesTable("初回投票（不変記録）", report.initial_votes) +
          renderVotesTable("議長統合に対する再投票", report.revotes);
      }

      function handleCouncilWsEvent(wid, payload) {
        if (payload.phase === "turn_started" && payload.turn) {
          if (!state.activeCouncilWid || state.activeCouncilWid === wid) {
            const exists = state.councilTurns.some((t) => t.child_working_id === payload.turn.child_working_id);
            if (!exists) {
              state.councilTurns.push({
                ...payload.turn,
                status: "running",
                phaseLabel: "待機中 (queued)",
                thinking: "",
                content: "",
              });
              renderCouncilTimeline();
            }
          }
        } else if (payload.phase === "turn" && payload.turn) {
          if (!state.activeCouncilWid || state.activeCouncilWid === wid) {
            const idx = state.councilTurns.findIndex((t) => t.child_working_id === payload.turn.child_working_id);
            const finalized = {
              ...payload.turn,
              status: "completed",
              phaseLabel: "完了 (completed)",
            };
            if (idx >= 0) state.councilTurns[idx] = finalized;
            else state.councilTurns.push(finalized);
            renderCouncilTimeline();
          }
        } else if (payload.phase === "completed" && payload.report) {
          renderCouncilReport(payload.report);
          appendLog("info", `議会完了 [${shortId(wid)}]: consensus=${payload.report.consensus}`);
        } else if (payload.phase === "started") {
          $("council-status-badge").textContent = "running";
          appendLog("info", `議会開始 [${shortId(wid)}]: ${payload.topic}`);
        } else if (payload.phase === "serial_fallback_required") {
          appendLog("warn", `議会同時ロード不可: ${payload.message}`);
        }
      }

      $("council-add-backend").addEventListener("change", () => syncModelDropdown("council-add-backend", "council-add-model"));
      $("btn-council-add").addEventListener("click", () => {
        const b = $("council-add-backend").value || "ollama";
        const m = $("council-add-model").value;
        if (!m) return;
        const role = $("council-add-role").value.trim() || "参加者";
        const depth = Number($("council-add-depth").value);
        state.councilParticipants.push({ model: `${b}:${m}`, role, depth });
        renderCouncilParticipants();
      });

      async function conveneCouncil(allowSerial) {
        const topic = $("council-topic").value.trim();
        if (!topic) {
          alert("議題を入力してください。");
          return;
        }
        if (state.councilParticipants.length < 2) {
          alert("参加モデルを 2 つ以上追加してください。");
          return;
        }
        const max_rounds = Number($("council-rounds").value) || 2;
        const chair_model = $("council-chair").value || undefined;
        const numCtxRaw = $("council-num-ctx").value.trim();
        const num_ctx = numCtxRaw ? Number(numCtxRaw) : undefined;
        const res = await fetch("/api/council", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-ui-session-id": state.uiSessionId,
          },
          body: JSON.stringify({
            topic,
            participants: state.councilParticipants,
            max_rounds,
            chair_model,
            allow_serial: allowSerial,
            num_ctx,
          }),
        });
        const data = await res.json().catch(() => ({}));
        if (res.status === 409 && data.code === "serial_fallback_required") {
          const ok = confirm(
            `${data.error}\n\n単一モデル直列切り替えモード（見積もり切替回数: 約 ${data.estimated_switches} 回）に切り替えて続行しますか？`
          );
          if (ok) {
            await conveneCouncil(true);
          }
          return;
        }
        if (!res.ok) {
          appendLog("err", `議会招集失敗: ${data.error || res.status}`);
          return;
        }
        state.activeCouncilWid = data.working_id;
        state.councilTurns = [];
        renderCouncilTimeline();
        $("council-status-badge").textContent = "queued";
        $("council-consensus-badge").textContent = "結論状態: 進行中";
        appendLog("info", `議会を招集しました: ${shortId(data.working_id)} (serial=${data.serial_mode})`);
      }

      $("btn-council-start").addEventListener("click", () => {
        conveneCouncil($("council-allow-serial").checked).catch((e) => {
          appendLog("err", `議会招集エラー: ${e.message}`);
        });
      });
      $("chat-backend").addEventListener("change", () => syncModelDropdown("chat-backend", "chat-model"));
      $("btn-chat-clear").addEventListener("click", () => {
        state.chatMessages = [];
        renderChat();
      });
      $("btn-chat-stop").addEventListener("click", async () => {
        if (!state.activeChatWid) return;
        if (!confirm(`実行中のチャット生成 (${state.activeChatWid}) を停止しますか？`)) {
          return;
        }
        try {
          await apiFetch(`/api/jobs/${encodeURIComponent(state.activeChatWid)}/cancel`, { method: "POST" });
        } catch (e) {
          appendLog("err", `チャット停止失敗: ${e.message}`);
        }
      });
      $("chat-form").addEventListener("submit", async (e) => {
        e.preventDefault();
        const prompt = $("chat-prompt").value.trim();
        if (!prompt) return;
        $("chat-prompt").value = "";
        try {
          await submitChatJob(prompt, null);
        } catch (err) {
          appendLog("err", `チャット送信失敗: ${err.message}`);
        }
      });

      function updateRamPreloadBtnVisibility() {
        const b = $("preload-backend")?.value || "";
        const btn = $("btn-ram-preload");
        if (btn) btn.style.display = (b === "llama-cpp") ? "" : "none";
      }
      $("preload-backend").addEventListener("change", () => {
        syncModelDropdown("preload-backend", "preload-model");
        updateRamPreloadBtnVisibility();
      });
      $("preload-model")?.addEventListener("change", () => updateModelCompatWarning("preload-backend", "preload-model"));
      $("chat-model")?.addEventListener("change", () => updateModelCompatWarning("chat-backend", "chat-model"));
      $("council-add-model")?.addEventListener("change", () => updateModelCompatWarning("council-add-backend", "council-add-model"));
      $("btn-ram-preload")?.addEventListener("click", async () => {
        const model = $("preload-model").value;
        if (!model) return;
        const btn = $("btn-ram-preload");
        btn.disabled = true;
        btn.textContent = "RAM 読込中...";
        state.localDataFlow = "ssd_to_ram";
        if (state.lastResources) renderResources(state.lastResources);
        try {
          const out = await apiFetch("/api/models/ram_preload", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ model }),
          });
          state.localDataFlow = null;
          renderResources(out.resources);
          appendLog("info", `モデルを RAM キャッシュへプリロードしました: ${model}`);
        } catch (e) {
          state.localDataFlow = null;
          appendLog("err", `RAM プリロード失敗 (${model}): ${e.message}`);
        } finally {
          btn.disabled = false;
          btn.textContent = "RAM プリロード";
        }
      });
      $("btn-ram-unload-all")?.addEventListener("click", async () => {
        try {
          const out = await apiFetch("/api/models/ram_unload_all", { method: "POST" });
          renderResources(out.resources);
          appendLog("info", `RAM キャッシュを全解放しました（対象: ${out.ram_unloaded_count ?? 0} 件）`);
        } catch (e) {
          appendLog("err", `RAM 全解放に失敗: ${e.message}`);
        }
      });
      $("btn-preload").addEventListener("click", async () => {
        const model = $("preload-model").value;
        if (!model) return;
        const btn = $("btn-preload");
        btn.disabled = true;
        btn.textContent = "ロード中...";
        setLocalVramActivity("loading");
        try {
          appendLog("info", `モデルの事前ロードを開始します: ${model}`);
          const out = await apiFetch("/api/models/preload", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ model }),
          });
          state.localVramActivity = null;
          renderResources(out.resources);
          appendLog("info", `事前ロード完了: ${model}`);
        } catch (e) {
          state.localVramActivity = null;
          updateVramActivityBadge("idle", state.hasLoadedModels);
          appendLog("err", `事前ロード失敗 (${model}): ${e.message}`);
        } finally {
          btn.disabled = false;
          btn.textContent = "事前ロード";
        }
      });
      const STORAGE_KEY_UNLOAD_MODE = "supervisor_unload_mode_v1";
      const unloadModeSel = $("unload-mode-select");
      if (unloadModeSel) {
        const savedMode = localStorage.getItem(STORAGE_KEY_UNLOAD_MODE);
        if (savedMode && ["all", "vram_only", "ram_only"].includes(savedMode)) {
          unloadModeSel.value = savedMode;
        }
        unloadModeSel.addEventListener("change", () => {
          localStorage.setItem(STORAGE_KEY_UNLOAD_MODE, unloadModeSel.value || "all");
          if (state.lastResources) renderResources(state.lastResources);
        });
      }
      $("btn-unload-all").addEventListener("click", async () => {
        const mode = $("unload-mode-select")?.value || "all";
        if (mode !== "ram_only") {
          setLocalVramActivity("unloading");
        }
        try {
          const out = await apiFetch(`/api/models/unload_all?mode=${encodeURIComponent(mode)}`, { method: "POST" });
          state.localVramActivity = null;
          renderResources(out.resources);
          loadModelCapabilities().catch(() => {});
          const vCount = (out.unloaded || []).length;
          const rCount = out.ram_unloaded_count ?? 0;
          if (mode === "all") {
            appendLog("info", `モデルを完全解放しました（VRAM: ${vCount} 件 / RAM: ${rCount} 件）`);
          } else if (mode === "ram_only") {
            appendLog("info", `RAM キャッシュを全解放しました（対象: ${rCount} 件）`);
          } else {
            appendLog("info", `VRAM を全開放しました（アンロード数: ${vCount} 件）`);
          }
        } catch (e) {
          state.localVramActivity = null;
          updateVramActivityBadge("idle", state.hasLoadedModels);
          appendLog("err", `モデル全解放に失敗: ${e.message}`);
        }
      });
      $("btn-refresh").addEventListener("click", () => refreshAll());
      $("btn-shutdown").addEventListener("click", async () => {
        if (!confirm("Tsukigasa LLM Supervisor（月暈）を安全終了しますか？（実行中ジョブを記録して終了します）")) {
          return;
        }
        try {
          await apiFetch("/api/shutdown", { method: "POST" });
          appendLog("warn", "安全終了要求を送信しました。スーパーバイザーを終了しています...");
          $("ws-dot").className = "dot err";
          $("ws-status").textContent = "終了中...";
        } catch (e) {
          appendLog("err", `安全終了要求に失敗: ${e.message}`);
        }
      });
      $("btn-clear-log").addEventListener("click", () => {
        state.logs = [];
        $("event-log").innerHTML = "";
      });

      function updateOptionsUi() {
        $("opt-refresh-ms").value = String(state.refreshMs);
        $("opt-history-secs").value = String(state.historySecs);
        const trSel = $("opt-transport-mode");
        if (trSel) trSel.value = state.transportMode;
        const pts = getMaxPoints();
        $("opt-points-info").textContent = state.refreshMs === 0
          ? "自動更新停止中"
          : `履歴幅: ${state.historySecs}秒 (${pts}点)`;
      }

      function restartMonitorTimer() {
        if (state.monitorTimerId != null) {
          clearInterval(state.monitorTimerId);
          state.monitorTimerId = null;
        }
        updateOptionsUi();
        if (state.refreshMs > 0) {
          state.monitorTimerId = setInterval(() => {
            if (state.transportMode === "http") {
              refreshResources().catch(() => {});
              refreshQueue().catch(() => {});
            }
            tickTelemetryCharts();
          }, state.refreshMs);
        }
      }

      $("opt-transport-mode").addEventListener("change", () => {
        state.transportMode = $("opt-transport-mode").value === "http" ? "http" : "ws";
        localStorage.setItem(STORAGE_KEY_TRANSPORT_MODE, state.transportMode);
        appendLog(
          "info",
          state.transportMode === "ws"
            ? "監視データ取得方式を WebSocket Push（適応 250/1000ms）に切り替えました"
            : "監視データ取得方式を HTTP GET ポーリングに切り替えました"
        );
      });
      state.modelCapabilities = [];

      function formatVerificationBadge(ver) {
        if (ver === "manual_override") return { cls: "st-thinking", label: "手動設定" };
        if (ver === "auto_detected") return { cls: "st-completed", label: "自動検出" };
        if (ver === "configured_unverified") return { cls: "st-generating", label: "設定済" };
        return { cls: "vram-state-idle", label: "未確認" };
      }

