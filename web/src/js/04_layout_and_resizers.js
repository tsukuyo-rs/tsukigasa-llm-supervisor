      function initChartLayoutControls() {
        const grid = $("telemetry-chart-grid");
        if (!grid) return;
        let draggedId = null;
        let currentDropZone = null;

        const clearDropIndicators = () => {
          grid.querySelectorAll(".chart-box").forEach((b) => {
            b.classList.remove("drop-top", "drop-bottom", "drop-left", "drop-right");
          });
        };

        const computeDropZone = (box, clientX, clientY) => {
          const r = box.getBoundingClientRect();
          const relY = (clientY - r.top) / Math.max(1, r.height);
          const relX = (clientX - r.left) / Math.max(1, r.width);
          if (relY < 0.28) return "top";
          if (relY > 0.72) return "bottom";
          return relX < 0.5 ? "left" : "right";
        };

        grid.querySelectorAll(".chart-box").forEach((box) => {
          box.addEventListener("dragstart", (e) => {
            if (e.target && e.target.classList && e.target.classList.contains("chart-resizer")) {
              e.preventDefault();
              return;
            }
            e.stopPropagation();
            draggedId = box.getAttribute("data-chart-id");
            box.classList.add("dragging");
            if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
          });
          box.addEventListener("dragend", () => {
            draggedId = null;
            currentDropZone = null;
            box.classList.remove("dragging");
            clearDropIndicators();
          });
          box.addEventListener("dragover", (e) => {
            e.preventDefault();
            if (!draggedId || draggedId === box.getAttribute("data-chart-id")) return;
            const zone = computeDropZone(box, e.clientX, e.clientY);
            if (currentDropZone !== zone || !box.classList.contains(`drop-${zone}`)) {
              clearDropIndicators();
              currentDropZone = zone;
              box.classList.add(`drop-${zone}`);
            }
          });
          box.addEventListener("dragleave", (e) => {
            if (!box.contains(e.relatedTarget)) {
              box.classList.remove("drop-top", "drop-bottom", "drop-left", "drop-right");
            }
          });
          box.addEventListener("drop", (e) => {
            e.preventDefault();
            const targetId = box.getAttribute("data-chart-id");
            const zone = currentDropZone || computeDropZone(box, e.clientX, e.clientY);
            clearDropIndicators();
            if (!draggedId || draggedId === targetId) return;
            const draggedEl = grid.querySelector(`.chart-box[data-chart-id="${draggedId}"]`);
            if (!draggedEl) return;

            if (zone === "top" || zone === "bottom") {
              grid.classList.add("layout-col");
            } else {
              grid.classList.remove("layout-col");
            }
            if (zone === "top" || zone === "left") {
              grid.insertBefore(draggedEl, box);
            } else {
              grid.insertBefore(draggedEl, box.nextSibling);
            }
            saveChartLayout();
            syncChartCanvasWidths();
            redrawAllCharts();
          });
        });

        window.addEventListener("resize", () => {
          syncChartCanvasWidths();
          redrawAllCharts();
        });

        grid.querySelectorAll(".chart-resizer").forEach((handle) => {
          handle.addEventListener("mousedown", (e) => {
            e.preventDefault();
            e.stopPropagation();
            const cid = handle.getAttribute("data-resize-chart");
            const canvas = $(cid === "tps" ? "tps-chart" : "vram-chart");
            if (!canvas) return;
            const startY = e.clientY;
            const startH = canvas.height || DEFAULT_CHART_HEIGHT;
            handle.classList.add("resizing");
            const onMove = (ev) => {
              applyChartHeight(cid, startH + (ev.clientY - startY));
              redrawAllCharts();
            };
            const onUp = () => {
              handle.classList.remove("resizing");
              document.removeEventListener("mousemove", onMove);
              document.removeEventListener("mouseup", onUp);
              saveChartLayout();
            };
            document.addEventListener("mousemove", onMove);
            document.addEventListener("mouseup", onUp);
          });
        });

        restoreChartLayout();
      }

      function applyJobsHeight(heightPx) {
        const wrap = $("jobs-table-wrap");
        if (!wrap) return;
        const clamped = Math.max(140, Math.min(900, Math.round(heightPx)));
        wrap.style.height = `${clamped}px`;
      }

      function resetJobsHeight() {
        localStorage.removeItem(STORAGE_KEY_JOBS_HEIGHT);
        applyJobsHeight(DEFAULT_JOBS_HEIGHT);
      }

      function initJobsHeightResizer() {
        const wrap = $("jobs-table-wrap");
        const handle = $("jobs-height-resizer");
        if (!wrap || !handle) return;
        const saved = Number(localStorage.getItem(STORAGE_KEY_JOBS_HEIGHT));
        if (saved >= 140 && saved <= 900) {
          applyJobsHeight(saved);
        }
        handle.addEventListener("mousedown", (e) => {
          e.preventDefault();
          const startY = e.clientY;
          const startH = wrap.getBoundingClientRect().height;
          handle.classList.add("resizing");
          const onMove = (ev) => {
            applyJobsHeight(startH + (ev.clientY - startY));
          };
          const onUp = () => {
            handle.classList.remove("resizing");
            document.removeEventListener("mousemove", onMove);
            document.removeEventListener("mouseup", onUp);
            localStorage.setItem(STORAGE_KEY_JOBS_HEIGHT, String(Math.round(wrap.getBoundingClientRect().height)));
          };
          document.addEventListener("mousemove", onMove);
          document.addEventListener("mouseup", onUp);
        });
      }

      function getPanelCols(sec) {
        const stored = Number(sec.dataset.cols);
        if (stored >= 3 && stored <= 12) return stored;
        return sec.classList.contains("col-6") ? 6 : 12;
      }

      function setPanelCols(sec, cols) {
        const clamped = Math.max(3, Math.min(12, Math.round(cols)));
        sec.dataset.cols = String(clamped);
        sec.classList.remove("col-6", "col-12");
        if (clamped >= 12) {
          sec.classList.add("col-12");
          sec.style.gridColumn = "";
        } else {
          sec.classList.add("col-6");
          sec.style.gridColumn = `span ${clamped}`;
        }
      }

      function savePanelLayout() {
        const main = $("view-monitor");
        if (!main) return;
        const items = Array.from(main.querySelectorAll(":scope > section.card[id]")).map((sec) => {
          const cols = getPanelCols(sec);
          return {
            id: sec.id,
            cols,
            span: cols >= 12 ? "col-12" : "col-6",
          };
        });
        localStorage.setItem(STORAGE_KEY_PANEL_LAYOUT, JSON.stringify(items));
      }

      function savePanelHeights() {
        const main = $("view-monitor");
        if (!main) return;
        const heights = {};
        main.querySelectorAll(":scope > section.card[id]").forEach((sec) => {
          if (sec.classList.contains("panel-sized") && sec.style.height) {
            heights[sec.id] = Math.round(sec.getBoundingClientRect().height);
          }
        });
        localStorage.setItem(STORAGE_KEY_PANEL_HEIGHTS, JSON.stringify(heights));
      }

      function restorePanelHeights() {
        let saved = null;
        try { saved = JSON.parse(localStorage.getItem(STORAGE_KEY_PANEL_HEIGHTS) || "null"); } catch {}
        if (!saved || typeof saved !== "object") return;
        Object.entries(saved).forEach(([id, h]) => {
          const sec = $(id);
          const heightNum = Number(h);
          if (sec && heightNum >= 140 && heightNum <= 1200) {
            sec.style.height = `${Math.round(heightNum)}px`;
            sec.classList.add("panel-sized");
          }
        });
      }

      function applyPanelLayout(items) {
        const main = $("view-monitor");
        if (!main || !Array.isArray(items)) return;
        items.forEach((it) => {
          const sec = $(it.id);
          if (!sec || sec.parentElement !== main) return;
          const cols = (typeof it.cols === "number" && it.cols >= 3 && it.cols <= 12)
            ? it.cols
            : (it.span === "col-6" ? 6 : 12);
          setPanelCols(sec, cols);
          main.appendChild(sec);
        });
        if (typeof state.updatePanelWidthResizers === "function") {
          state.updatePanelWidthResizers();
        }
        syncChartCanvasWidths();
        redrawAllCharts();
      }

      function resetPanelLayout() {
        localStorage.removeItem(STORAGE_KEY_PANEL_LAYOUT);
        localStorage.removeItem(STORAGE_KEY_PANEL_HEIGHTS);
        const main = $("view-monitor");
        if (main) {
          main.querySelectorAll(":scope > section.card[id]").forEach((sec) => {
            sec.style.height = "";
            sec.style.gridColumn = "";
            delete sec.dataset.cols;
            sec.classList.remove("panel-sized");
          });
        }
        applyPanelLayout(DEFAULT_PANEL_LAYOUT);
      }

      function initPanelLayoutControls() {
        const main = $("view-monitor");
        if (!main) return;
        let dropLine = $("panel-drop-line");
        if (!dropLine) {
          dropLine = document.createElement("div");
          dropLine.id = "panel-drop-line";
          dropLine.className = "panel-drop-line";
          main.appendChild(dropLine);
        }

        let draggedPanelId = null;
        let currentPlan = null;

        const hideDropLine = () => {
          dropLine.style.display = "none";
          dropLine.classList.remove("invalid");
        };

        // 画面上のパネルを実際の Y 座標（同じ行）でグルーピングする
        const getPanelRows = () => {
          const secs = Array.from(main.querySelectorAll(":scope > section.card[id]"));
          const rows = [];
          for (const sec of secs) {
            const rect = sec.getBoundingClientRect();
            const existing = rows.find((row) => Math.abs(row.top - rect.top) < 12);
            if (existing) {
              existing.panels.push(sec);
              existing.left = Math.min(existing.left, rect.left);
              existing.right = Math.max(existing.right, rect.right);
              existing.top = Math.min(existing.top, rect.top);
              existing.bottom = Math.max(existing.bottom, rect.bottom);
            } else {
              rows.push({
                panels: [sec],
                left: rect.left,
                right: rect.right,
                top: rect.top,
                bottom: rect.bottom,
              });
            }
          }
          return rows;
        };

        const computeZone = (sec, clientX, clientY) => {
          const r = sec.getBoundingClientRect();
          const relY = (clientY - r.top) / Math.max(1, r.height);
          const relX = (clientX - r.left) / Math.max(1, r.width);
          if (relY < 0.28) return "top";
          if (relY > 0.72) return "bottom";
          return relX < 0.5 ? "left" : "right";
        };

        const evaluateDrop = (draggedSec, targetSec, zone) => {
          const rows = getPanelRows();
          const targetRowIdx = rows.findIndex((row) => row.panels.includes(targetSec));
          const draggedRowIdx = rows.findIndex((row) => row.panels.includes(draggedSec));
          if (targetRowIdx < 0) return { valid: false, zone };
          const targetRow = rows[targetRowIdx];
          const mainRect = main.getBoundingClientRect();

          if (zone === "left" || zone === "right") {
            const othersInRow = targetRow.panels.filter((p) => p !== draggedSec);
            // すでに 2 列埋まっている行への 3 列目追加は不可
            let valid = othersInRow.length < 2;
            // すでに同じ 2 列行にいて並び順も変わらない場合は移動不要（不可）
            if (valid && draggedRowIdx === targetRowIdx && targetRow.panels.length === 2) {
              const curLeft = targetRow.panels[0];
              if ((zone === "left" && curLeft === draggedSec) || (zone === "right" && curLeft === targetSec)) {
                valid = false;
              }
            }
            const tr = targetSec.getBoundingClientRect();
            const x = (zone === "left" ? tr.left - 8 : tr.right + 4) - mainRect.left;
            const y = tr.top - mainRect.top + 4;
            const h = Math.max(16, tr.height - 8);
            return {
              valid,
              zone,
              targetRow,
              line: { left: x, top: y, width: 4, height: h },
            };
          } else {
            // 上／下：行全体（2列なら2つにまたがる全幅）へ全幅挿入
            let valid = true;
            if (draggedSec.classList.contains("col-12") && draggedRowIdx >= 0) {
              if (zone === "top" && draggedRowIdx === targetRowIdx - 1) valid = false;
              if (zone === "bottom" && draggedRowIdx === targetRowIdx + 1) valid = false;
            }
            const x = targetRow.left - mainRect.left + 4;
            const w = Math.max(40, targetRow.right - targetRow.left - 8);
            const y = (zone === "top" ? targetRow.top - 8 : targetRow.bottom + 4) - mainRect.top;
            return {
              valid,
              zone,
              targetRow,
              line: { left: x, top: y, width: w, height: 4 },
            };
          }
        };

        const showDropLine = (plan) => {
          if (!plan || !plan.line) {
            hideDropLine();
            return;
          }
          dropLine.style.display = "block";
          dropLine.style.left = `${Math.round(plan.line.left)}px`;
          dropLine.style.top = `${Math.round(plan.line.top)}px`;
          dropLine.style.width = `${Math.round(plan.line.width)}px`;
          dropLine.style.height = `${Math.round(plan.line.height)}px`;
          dropLine.classList.toggle("invalid", !plan.valid);
        };

        const updatePanelWidthResizers = () => {
          main.querySelectorAll(":scope > section.card[id]").forEach((s) => {
            s.classList.remove("has-width-resizer");
          });
          for (const row of getPanelRows()) {
            if (row.panels.length === 2) {
              row.panels[0].classList.add("has-width-resizer");
            }
          }
        };
        state.updatePanelWidthResizers = updatePanelWidthResizers;

        main.querySelectorAll(":scope > section.card[id]").forEach((sec) => {
          // 高さ変更ハンドル（下端ドラッグ）
          if (!sec.querySelector(":scope > .panel-height-resizer")) {
            const hResizer = document.createElement("div");
            hResizer.className = "panel-height-resizer";
            hResizer.title = "ドラッグしてパネルの高さを変更";
            hResizer.addEventListener("mousedown", (e) => {
              e.preventDefault();
              e.stopPropagation();
              const startY = e.clientY;
              const startH = sec.getBoundingClientRect().height;
              hResizer.classList.add("resizing");
              const onMove = (ev) => {
                const nextH = Math.max(140, Math.min(1200, Math.round(startH + (ev.clientY - startY))));
                sec.style.height = `${nextH}px`;
                sec.classList.add("panel-sized");
                if (sec.id === "panel-telemetry") {
                  syncChartCanvasWidths();
                  redrawAllCharts();
                }
              };
              const onUp = () => {
                hResizer.classList.remove("resizing");
                document.removeEventListener("mousemove", onMove);
                document.removeEventListener("mouseup", onUp);
                savePanelHeights();
              };
              document.addEventListener("mousemove", onMove);
              document.addEventListener("mouseup", onUp);
            });
            sec.appendChild(hResizer);
          }

          // 横並び 2 列の幅比率変更ハンドル（左パネル右端ドラッグ、3:9〜9:3）
          if (!sec.querySelector(":scope > .panel-width-resizer")) {
            const wResizer = document.createElement("div");
            wResizer.className = "panel-width-resizer";
            wResizer.title = "ドラッグして左右パネルの幅比率を変更";
            wResizer.addEventListener("mousedown", (e) => {
              e.preventDefault();
              e.stopPropagation();
              const row = getPanelRows().find((r) => r.panels.length === 2 && r.panels[0] === sec);
              if (!row) return;
              const rightSec = row.panels[1];
              const mainRect = main.getBoundingClientRect();
              wResizer.classList.add("resizing");
              const onMove = (ev) => {
                const ratio = (ev.clientX - mainRect.left) / Math.max(1, mainRect.width);
                const leftCols = Math.max(3, Math.min(9, Math.round(ratio * 12)));
                const rightCols = 12 - leftCols;
                setPanelCols(sec, leftCols);
                setPanelCols(rightSec, rightCols);
                syncChartCanvasWidths();
                redrawAllCharts();
              };
              const onUp = () => {
                wResizer.classList.remove("resizing");
                document.removeEventListener("mousemove", onMove);
                document.removeEventListener("mouseup", onUp);
                savePanelLayout();
                syncChartCanvasWidths();
                redrawAllCharts();
              };
              document.addEventListener("mousemove", onMove);
              document.addEventListener("mouseup", onUp);
            });
            sec.appendChild(wResizer);
          }

          const h2 = sec.querySelector(":scope > h2");
          if (h2) {
            const titleSpan = h2.querySelector("span");
            if (titleSpan && !titleSpan.querySelector(".drag-grip")) {
              const grip = document.createElement("span");
              grip.className = "drag-grip";
              grip.textContent = "⋮⋮";
              titleSpan.prepend(grip);
            }
            h2.title = "見出しをドラッグしてパネル位置を上下左右に変更（最大2列）";
            h2.addEventListener("mousedown", (e) => {
              if (e.target && e.target.closest("button, select, input")) return;
              sec.setAttribute("draggable", "true");
            });
            h2.addEventListener("mouseup", () => {
              sec.removeAttribute("draggable");
            });
          }

          sec.addEventListener("dragstart", (e) => {
            if (e.target !== sec) return;
            draggedPanelId = sec.id;
            sec.classList.add("dragging");
            if (e.dataTransfer) {
              e.dataTransfer.effectAllowed = "move";
              e.dataTransfer.setData("text/plain", sec.id);
            }
          });
          sec.addEventListener("dragend", () => {
            draggedPanelId = null;
            currentPlan = null;
            sec.classList.remove("dragging");
            sec.removeAttribute("draggable");
            hideDropLine();
          });
          sec.addEventListener("dragover", (e) => {
            if (!draggedPanelId || draggedPanelId === sec.id) return;
            e.preventDefault();
            const draggedEl = $(draggedPanelId);
            if (!draggedEl) return;
            const zone = computeZone(sec, e.clientX, e.clientY);
            currentPlan = evaluateDrop(draggedEl, sec, zone);
            if (e.dataTransfer) {
              e.dataTransfer.dropEffect = currentPlan.valid ? "move" : "none";
            }
            showDropLine(currentPlan);
          });
          sec.addEventListener("drop", (e) => {
            if (!draggedPanelId || draggedPanelId === sec.id) return;
            e.preventDefault();
            const draggedEl = $(draggedPanelId);
            const plan = currentPlan || (draggedEl ? evaluateDrop(draggedEl, sec, computeZone(sec, e.clientX, e.clientY)) : null);
            hideDropLine();
            currentPlan = null;
            // 移動不可（赤線）の場合は移動をキャンセル
            if (!draggedEl || !plan || !plan.valid || draggedEl.parentElement !== main) return;

            // 移動前に同じ 2 列行にいた相方パネルを記録しておく
            const rowsBefore = getPanelRows();
            const sourceRowBefore = rowsBefore.find((r) => r.panels.includes(draggedEl));
            const formerPartner = (sourceRowBefore && sourceRowBefore.panels.length === 2)
              ? sourceRowBefore.panels.find((p) => p !== draggedEl)
              : null;

            if (plan.zone === "top" || plan.zone === "bottom") {
              setPanelCols(draggedEl, 12);
              const rowPanels = plan.targetRow.panels;
              if (plan.zone === "top") {
                main.insertBefore(draggedEl, rowPanels[0]);
              } else {
                main.insertBefore(draggedEl, rowPanels[rowPanels.length - 1].nextSibling);
              }
            } else {
              setPanelCols(draggedEl, 6);
              setPanelCols(sec, 6);
              if (plan.zone === "left") {
                main.insertBefore(draggedEl, sec);
              } else {
                main.insertBefore(draggedEl, sec.nextSibling);
              }
            }

            // 2 列行から片方を移動して単独になった相方を 2 列分（col-12）へ自動拡張
            if (formerPartner && formerPartner !== sec) {
              setPanelCols(formerPartner, 12);
            }
            // 念のため全行を走査し、1 個しか残っていない col-6 行も col-12 へ正規化
            for (const row of getPanelRows()) {
              if (row.panels.length === 1 && getPanelCols(row.panels[0]) < 12) {
                setPanelCols(row.panels[0], 12);
              }
            }

            updatePanelWidthResizers();
            savePanelLayout();
            syncChartCanvasWidths();
            redrawAllCharts();
          });
        });

        let saved = null;
        try { saved = JSON.parse(localStorage.getItem(STORAGE_KEY_PANEL_LAYOUT) || "null"); } catch {}
        if (Array.isArray(saved) && saved.length) {
          applyPanelLayout(saved);
        }
        restorePanelHeights();
        updatePanelWidthResizers();
      }

      function renderQueue(q) {
        if (!q) return;
        $("slots-badge").textContent = `slots: ${q.active_slots} / ${q.max_concurrent_inferences}`;
        const activeIds = q.active_working_ids || [];
        $("active-jobs-text").textContent = activeIds.length
          ? `実行中ジョブ: ${activeIds.join(", ")}`
          : "実行中ジョブ: なし";

        const tbody = $("queue-body");
        const activeItems = q.active_items || [];
        const queuedItems = q.queued || [];
        if (!activeItems.length && !queuedItems.length) {
          state.prevQueueScores.clear();
          tbody.innerHTML = '<tr><td colspan="7" class="muted">実行中・待機中ジョブなし</td></tr>';
          return;
        }

        // FLIP (First): 更新前の各行の画面上 Y 座標を記録
        const prevTops = new Map();
        tbody.querySelectorAll("tr[data-wid]").forEach((tr) => {
          prevTops.set(tr.getAttribute("data-wid"), tr.getBoundingClientRect().top);
        });
        const prevScores = state.prevQueueScores;
        const nextScores = new Map();
        const isInitialEmpty = prevTops.size === 0;

        const scoreClassFor = (wid, score) => {
          nextScores.set(wid, score);
          if (!prevScores.has(wid)) return "";
          const prev = prevScores.get(wid);
          if (score > prev) return " queue-score-up";
          if (score < prev) return " queue-score-down";
          return "";
        };
        const rowClassFor = (wid) => (!isInitialEmpty && !prevTops.has(wid) ? "queue-row-enter" : "");

        const activeRows = activeItems.map((item) => {
          const ph = state.jobPhases.get(item.working_id) || { key: "running", label: "running" };
          const scCls = scoreClassFor(item.working_id, Number(item.effective_score));
          const rCls = rowClassFor(item.working_id);
          return `
          <tr data-wid="${esc(item.working_id)}" class="${rCls}">
            <td><span class="status-badge st-${esc(ph.key)}">${esc(ph.label)}</span></td>
            <td class="mono cell-ellipsis" title="${esc(item.working_id)}">${esc(item.working_id)}</td>
            <td>${esc(item.route)}</td>
            <td class="mono cell-ellipsis" title="${esc(item.model)}">${esc(item.model)}</td>
            <td class="mono">${esc(item.elapsed_secs)}s</td>
            <td class="mono${scCls}">${esc(item.effective_score)} (+${esc(item.priority_boost)})</td>
            <td><button class="danger small" data-qcancel="${esc(item.working_id)}">キャンセル</button></td>
          </tr>
        `;
        });
        const queuedRows = queuedItems.map((item) => {
          const scCls = scoreClassFor(item.working_id, Number(item.effective_score));
          const rCls = rowClassFor(item.working_id);
          return `
          <tr data-wid="${esc(item.working_id)}" class="${rCls}">
            <td><span class="status-badge st-queued">queued</span></td>
            <td class="mono cell-ellipsis" title="${esc(item.working_id)}">${esc(item.working_id)}</td>
            <td>${esc(item.route)}</td>
            <td class="mono cell-ellipsis" title="${esc(item.model)}">${esc(item.model)}</td>
            <td class="mono">${esc(item.wait_secs)}s</td>
            <td class="mono${scCls}">${esc(item.effective_score)} (+${esc(item.priority_boost)})</td>
            <td><button class="small" data-boost="${esc(item.working_id)}" data-cur="${esc(item.priority_boost)}">優先度+1</button></td>
          </tr>
        `;
        });
        tbody.innerHTML = activeRows.concat(queuedRows).join("");
        state.prevQueueScores = nextScores;

        // FLIP (Last / Invert / Play): 順位が変わった行を滑らかにスライド移動
        const reduceMotion = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
        if (!reduceMotion && prevTops.size > 0) {
          const moving = [];
          tbody.querySelectorAll("tr[data-wid]").forEach((tr) => {
            const wid = tr.getAttribute("data-wid");
            if (!prevTops.has(wid)) return;
            const deltaY = prevTops.get(wid) - tr.getBoundingClientRect().top;
            if (Math.abs(deltaY) > 1) {
              tr.classList.add("queue-row-moving");
              tr.style.transition = "none";
              tr.style.transform = `translateY(${deltaY}px)`;
              moving.push(tr);
            }
          });
          if (moving.length > 0) {
            requestAnimationFrame(() => {
              requestAnimationFrame(() => {
                moving.forEach((tr) => {
                  tr.style.transition = "transform 320ms cubic-bezier(0.22, 1, 0.36, 1)";
                  tr.style.transform = "translateY(0)";
                  tr.addEventListener("transitionend", () => {
                    tr.classList.remove("queue-row-moving");
                    tr.style.transition = "";
                    tr.style.transform = "";
                  }, { once: true });
                });
              });
            });
          }
        }
        tbody.querySelectorAll("button[data-qcancel]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const wid = btn.getAttribute("data-qcancel");
            if (!confirm(`実行中ジョブ (${wid}) をキャンセルしますか？`)) {
              return;
            }
            try {
              await apiFetch(`/api/jobs/${encodeURIComponent(wid)}/cancel`, { method: "POST" });
              appendLog("warn", `キャンセル要求を送信しました: ${shortId(wid)}`);
              await refreshQueue();
              await refreshJobs();
            } catch (e) {
              appendLog("err", `キャンセル失敗: ${e.message}`);
            }
          });
        });
        tbody.querySelectorAll("button[data-boost]").forEach((btn) => {
          btn.addEventListener("click", async () => {
            const wid = btn.getAttribute("data-boost");
            const nextBoost = Number(btn.getAttribute("data-cur") || "0") + 1;
            try {
              await apiFetch(`/api/queue/${encodeURIComponent(wid)}/priority`, {
                method: "POST",
                headers: { "Content-Type": "application/json" },
                body: JSON.stringify({ priority_boost: nextBoost }),
              });
              appendLog("info", `優先度を変更しました: ${shortId(wid)} -> +${nextBoost}`);
              await refreshQueue();
            } catch (e) {
              appendLog("err", `優先度変更失敗: ${e.message}`);
            }
          });
        });
      }

