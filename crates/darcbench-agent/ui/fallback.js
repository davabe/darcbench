/*
 * DARCBench built-in console.
 *
 * Served as a separate file rather than inline so the agent's Content-Security
 * -Policy can stay at `script-src 'self'` with no `unsafe-inline` escape hatch.
 *
 * Auth flow, mirroring the React UI:
 *   1. Read the token from the fragment, accepting legacy query links.
 *   2. POST it to /api/v1/session, which sets an HttpOnly session cookie.
 *   3. Strip the token from the address bar so it does not linger in history.
 *   4. Keep the token in memory for the `Authorization` header, which mutating
 *      requests require (the cookie alone is refused, as CSRF protection).
 */
(function () {
  "use strict";

  var token = null;
  var runId = null;
  var source = null;
  var lastSeq = -1;
  var incomplete = false;
  var finalLabel = null;
  var calibrated = false;
  var unsaved = [];
  var metrics = new Map();
  var metricsTimer = null;
  var preview = null;
  var busy = false;
  var apiRoot = "./api/v1";

  var $ = function (id) { return document.getElementById(id); };

  function setText(id, value) {
    var el = $(id);
    if (el) { el.textContent = value; }
  }

  function log(kind, detail) {
    var el = $("log");
    if (!el) { return; }
    var line = document.createElement("div");
    var label = document.createElement("b");
    label.textContent = kind;
    line.appendChild(label);
    if (detail) { line.appendChild(document.createTextNode(" " + detail)); }
    el.appendChild(line);
    // Keep the DOM bounded: a deep run emits thousands of events, and an
    // unbounded log would make the browser the slowest part of the system.
    while (el.childElementCount > 400) { el.removeChild(el.firstChild); }
    el.scrollTop = el.scrollHeight;
  }

  function api(path, options) {
    options = options || {};
    options.headers = options.headers || {};
    if (token) { options.headers["Authorization"] = "Bearer " + token; }
    options.credentials = "same-origin";
    return fetch(path, options).then(function (response) {
      if (!response.ok) {
        return response.json().catch(function () { return {}; }).then(function (body) {
          throw new Error(body.message || (response.status + " " + response.statusText));
        });
      }
      return response.json();
    });
  }

  function fmt(value, digits) {
    if (value === null || value === undefined || !isFinite(value)) { return "—"; }
    return Number(value).toFixed(digits === undefined ? 0 : digits);
  }

  function gib(bytes) {
    if (bytes == null || !isFinite(bytes) || bytes < 0) { return "—"; }
    if (bytes > 0 && bytes < 0.05 * 1073741824) { return "<0.1 GiB"; }
    return (bytes / 1073741824).toFixed(1) + " GiB";
  }

  function setState(text, cls) {
    var el = $("state");
    if (!el) { return; }
    el.textContent = text;
    el.className = "state " + (cls || "");
  }

  // --- bootstrap ----------------------------------------------------------

  function bootstrap() {
    var params = new URLSearchParams(window.location.hash.slice(1));
    token = params.get("token") || new URLSearchParams(window.location.search).get("token");

    var ready = token
      ? api(apiRoot + "/session", { method: "POST" })
          .then(function () {
            // Remove the secret from the address bar, history and any future
            // Referer header.
            window.history.replaceState({}, "", window.location.pathname);
          })
      : Promise.resolve();

    return ready
      .then(function () { return api(apiRoot + "/meta"); })
      .then(function (meta) {
        calibrated = meta.scoring_calibrated === true;
        if (!calibrated) {
          var banner = $("calibration");
          if (banner) { banner.hidden = false; }
          setText(
            "calibration-text",
            "Scoring model " + meta.scoring_model + " has not been calibrated against a physical " +
            "DARC-REF-1 reference machine. Raw measurements are real; the derived scores are " +
            "development output and are not comparable with any calibrated release."
          );
        }
        return api(apiRoot + "/profiles");
      })
      .then(function (data) {
        var select = $("profile");
        if (!select) { return; }
        select.innerHTML = "";
        data.profiles.forEach(function (profile) {
          var option = document.createElement("option");
          option.value = profile.key;
          option.textContent =
            profile.key + " (" + profile.nominal_minutes[0] + "–" +
            profile.nominal_minutes[1] + " min)" + (profile.available ? "" : " — unavailable");
          option.disabled = !profile.available;
          select.appendChild(option);
        });
        var firstAvailable = data.profiles.find(function (p) { return p.available; });
        if (firstAvailable) { select.value = firstAvailable.key; }
        return api(apiRoot + "/runs?view=active");
      })
      .then(function (data) {
        $("readonly").hidden = Boolean(token);
        unsaved = unsavedRunIds(data);
        var active = data.runs.find(function (run) {
          return ["created", "preflight", "running", "finalizing"].includes(run.state);
        });
        if (active) {
          runId = active.run_id;
          // An active custom plan need not be available for a new run.
          var picker = $("profile");
          if (!Array.from(picker.options).some(function (option) { return option.value === active.profile; })) {
            var current = document.createElement("option");
            current.id = "active-profile";
            current.value = active.profile;
            current.textContent = active.profile;
            current.disabled = true;
            picker.appendChild(current);
          }
          $("profile").value = active.profile;
          setState(active.state, "warn");
          listen(runId);
        }
        controls();
      })
      .catch(function (error) {
        log("error", error.message);
        setState("could not load agent", "bad");
      });
  }

  // --- run control ---------------------------------------------------------

  function controls() {
    renderUnsaved();
    var option = $("profile").selectedOptions[0];
    var locked = !token || busy || Boolean(runId);
    $("profile").disabled = locked;
    $("check").disabled = locked || !option || option.disabled;
    $("cancel").disabled = !token || !runId || busy;
    $("start").disabled = $("check").disabled || !preview || preview.profile !== $("profile").value ||
      !(preview.passed || (preview.canOverride && $("ack").checked));
  }

  function renderUnsaved() {
    var links = $("unsaved-links");
    $("unsaved").hidden = !unsaved.length;
    links.replaceChildren();
    if (!unsaved.length) { return; }
    if (runId) { links.textContent = "Downloads resume after the current run."; return; }
    unsaved.forEach(function (id) {
      var row = document.createElement("p");
      var link = document.createElement("a");
      link.href = apiRoot + "/runs/" + encodeURIComponent(id) + "/bundle";
      link.download = id + ".json";
      link.textContent = "Download JSON · " + id;
      row.appendChild(link);
      links.appendChild(row);
    });
  }

  function resetPreview() {
    preview = null;
    $("ack").checked = false;
    $("ack").disabled = true;
    $("preflight").hidden = true;
    controls();
  }

  function postPlan(path, profile, force) {
    return api(apiRoot + path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ profile: profile, force: force })
    });
  }

  function estimate(bytes) {
    if (!Number.isFinite(bytes)) { return "unknown"; }
    return bytes < 1048576 ? bytes + " B" : fmt(bytes / 1048576, 1) + " MiB";
  }

  function checkPlan() {
    if ($("check").disabled) { return; }
    var profile = $("profile").value;
    busy = true;
    resetPreview();
    setState("checking", "warn");
    postPlan("/preflight", profile, false)
      .then(function (check) {
        var blocked = check.findings.some(function (finding) { return finding.blocking; });
        var canOverride = check.risk === "production_risk" && !check.passed && !blocked &&
          check.findings.some(function (finding) { return finding.severity === "warning"; });
        setText("risk", profile + " · " + check.risk.replace(/_/g, " ") + " · about " +
          check.estimated_duration_s + "s");
        setText("costs", "Estimated peak memory " + estimate(check.estimated_peak_memory_bytes) +
          " · disk space " + estimate(check.estimated_bytes_written) +
          " · total writes " + estimate(check.estimated_write_volume_bytes) +
          " · HTTP response limit " + estimate(check.estimated_network_bytes));
        var list = $("findings");
        list.replaceChildren();
        check.findings.forEach(function (finding) {
          var item = document.createElement("li");
          item.textContent = (finding.blocking ? "BLOCKING " : "") +
            finding.severity + " · " + finding.check + " · " + finding.message;
          list.appendChild(item);
        });
        $("ack-label").hidden = !canOverride;
        $("ack").disabled = !canOverride;
        $("preflight").hidden = false;
        preview = { profile: profile, passed: check.passed && !blocked, canOverride: canOverride };
        setState(preview.passed ? "ready" : canOverride ? "confirmation required" : "blocked",
          preview.passed ? "ok" : "warn");
      })
      .catch(function (error) {
        log("error", error.message);
        setState("preflight failed", "bad");
      })
      .finally(function () { busy = false; controls(); });
  }

  function start() {
    if ($("start").disabled || !preview) { return; }
    var plan = preview;
    var force = plan.canOverride && $("ack").checked;
    busy = true;
    resetPreview();
    metrics.clear();
    renderMetrics();
    setText("s-total", "—");
    var categories = $("s-categories");
    if (categories) { categories.innerHTML = ""; }

    setText("artifacts", "");
    postPlan("/runs", plan.profile, force)
      .then(function (run) {
        runId = run.run_id;
        log("run.accepted", runId);
        setState("running", "warn");
        listen(runId);
      })
      .catch(function (error) {
        log("error", error.message);
        setState("failed to start", "bad");
      })
      .finally(function () { busy = false; controls(); });
  }

  function cancel() {
    if (!runId) { return; }
    $("cancel").disabled = true;
    setState("cancelling", "warn");
    api(apiRoot + "/runs/" + encodeURIComponent(runId) + "/cancel", { method: "POST" })
      .catch(function (error) { log("error", error.message); controls(); });
  }

  // --- event stream ---------------------------------------------------------

  function listen(id, retry = true) {
    if (source) { source.close(); }
    if (retry) {
      lastSeq = -1;
      incomplete = false;
      finalLabel = null;
      setText("s-label", "Total (provisional)");
    }
    // EventSource cannot set headers, so the session cookie authenticates the
    // stream. Streaming is read-only, so cookie auth carries no CSRF risk.
    source = new EventSource(apiRoot + "/runs/" + encodeURIComponent(id) + "/events");
    var current = source;
    var reader = liveReader(id);
    current.onopen = reader.opened;
    function receive(message) {
      if (current !== source) { return; }
      var event = reader.read(message);
      if (event) { handle(event); }
    }
    source.onmessage = receive;
    source.onerror = function () {
      if (source !== current) { return; }
      if (!reader.needsFreshReplay() && current.readyState !== EventSource.CLOSED) {
        log("stream", "Disconnected. The browser will retry.");
        return;
      }
      current.close();
      if (retry) {
        // An expired cookie and an evicted cursor look the same from here.
        // Renew the session with the token still in memory, then try once.
        (token ? api(apiRoot + "/session", { method: "POST" }) : Promise.resolve())
          .catch(function () {})
          .then(function () { if (source === current) { listen(id, false); } });
      } else {
        missingScores();
        retireLive();
        renderMetrics();
        setState("disconnected", "bad");
        log("stream", "Reopen the agent URL to reconnect.");
      }
    };
    ["run.created", "run.preflight.started", "run.preflight.completed", "module.queued",
     "module.preparing", "module.warmup", "module.started", "module.sample", "module.telemetry",
     "module.warning", "module.completed", "module.failed", "module.cancelled",
     "score.provisional", "score.final", "report.generated", "run.completed",
     "run.invalidated", "stream.heartbeat"].forEach(function (kind) {
      source.addEventListener(kind, receive);
    });
  }

  function handle(event) {
    if (event.seq <= lastSeq) { return; }
    if (event.seq !== lastSeq + 1) {
      incomplete = true;
      missingScores();
      retireLive();
      renderMetrics();
      log("stream", "Some events are missing. Use the final report for complete results.");
    }
    lastSeq = event.seq;
    switch (event.type) {
      case "run.created":
        log("run.created", event.profile + " · " + event.modules.length + " module(s)");
        break;

      case "run.preflight.completed":
        log("preflight", event.risk + (event.passed ? " · passed" : " · BLOCKED") +
          " · ~" + event.estimated_duration_s + "s");
        event.findings.forEach(function (finding) {
          log("  " + finding.severity, finding.check + ": " + finding.message);
        });
        break;

      case "module.started":
        $("progress").value = 0;
        setText("t-module", event.module.id);
        log("module.started", event.module.id + "@" + event.module.version);
        break;

      case "module.sample":
        if (!event.warmup) {
          storeMetric(event.module, null, event.metric_key, event.value, event.unit, null);
          scheduleMetrics();
        }
        var progress = $("progress");
        if (progress) { progress.value = event.module_progress; }
        break;

      case "module.telemetry":
        setText("t-cpu", event.cpu_unavailable ? "—" : fmt(event.cpu_busy_pct, 1) + " %");
        setText("t-external", event.cpu_unavailable || event.cpu_external_unavailable
          ? "—" : fmt(event.cpu_external_busy_pct, 1) + " %");
        setText("t-steal", event.cpu_unavailable ? "—" : fmt(event.cpu_steal_pct, 2) + " %");
        setText("t-load", event.procfs && !event.procfs.load1 ? "—" : fmt(event.load1, 2));
        setText("t-mem", !event.mem_total_bytes || (event.procfs && !event.procfs.memory)
          ? "—" : gib(event.mem_used_bytes) + " / " + gib(event.mem_total_bytes));
        setText("t-freq", event.cpu_freq_mhz ? fmt(event.cpu_freq_mhz, 0) + " MHz" : "n/a");
        break;

      case "module.warning":
        log("warning", event.code + ": " + event.message);
        break;

      case "module.completed":
        retireLive(event.result.module.id);
        rememberResult(event.result);
        scheduleMetrics();
        log("module.completed", event.result.module.id + " · " + event.result.status);
        break;

      case "module.cancelled":
      case "module.failed":
        retireLive(event.module.id);
        scheduleMetrics();
        log(event.type, event.module.id + " " + (event.error || ""));
        break;

      case "score.provisional":
      case "score.final":
        finalLabel = event.type === "score.final"
          ? (calibrated && !event.uncalibrated ? "Total" : "Total (uncalibrated)") : null;
        if (!incomplete) { renderScores(event); }
        break;

      case "report.generated":
        setText("artifacts",
          "Bundle " + event.bundle_sha256 + " (" + event.bytes + " bytes). " +
          "Formats: " + event.formats.join(", ") + ".");
        break;

      case "run.completed":
        if (event.state !== "completed" || event.verdict.state === "invalid") {
          withholdScores();
          setState(event.state, "bad");
        } else {
          if (incomplete || !finalLabel) { missingScores(); }
          else { setText("s-label", finalLabel); }
          setState(event.state, "ok");
        }
        log("run.completed",
          event.state + " · verdict " + event.verdict.state +
          " · " + event.modules_completed + " completed, " + event.modules_failed + " failed");
        event.verdict.reasons.forEach(function (reason) {
          log("  verdict", typeof reason === "string" ? reason : JSON.stringify(reason));
        });
        finish();
        if (event.state === "failed") {
          api(apiRoot + "/runs?view=active").then(function (data) {
            unsaved = unsavedRunIds(data);
            renderUnsaved();
          }).catch(function () {
            log("error", "Could not check for unsaved results. Reload before stopping the agent.");
          });
        }
        break;

      case "run.invalidated":
        withholdScores();
        setState("invalidated", "bad");
        finish();
        break;

      default:
        break;
    }
  }

  function finish() {
    if (source) { source.close(); source = null; }
    retireLive();
    renderMetrics();
    var progress = $("progress");
    if (progress) { progress.value = 1; }
    if (runId) {
      var reportLink = document.createElement("a");
      reportLink.href = apiRoot + "/runs/" + encodeURIComponent(runId) + "/report";
      reportLink.textContent = "Open full HTML report";
      var artifacts = $("artifacts");
      if (artifacts) {
        artifacts.appendChild(document.createTextNode(" "));
        artifacts.appendChild(reportLink);
        var bundleLink = document.createElement("a");
        bundleLink.href = apiRoot + "/runs/" + encodeURIComponent(runId) + "/bundle";
        bundleLink.textContent = "Download JSON bundle";
        artifacts.appendChild(document.createTextNode(" · "));
        artifacts.appendChild(bundleLink);
      }
    }
    runId = null;
    var current = $("active-profile");
    if (current) { current.remove(); }
    var picker = $("profile");
    if (!picker.selectedOptions[0] || picker.selectedOptions[0].disabled) {
      var available = Array.from(picker.options).find(function (option) { return !option.disabled; });
      if (available) { picker.value = available.value; }
    }
    controls();
  }

  // --- rendering ---------------------------------------------------------------

  function storeMetric(module, cycle, key, value, unit, cv) {
    metrics.set(JSON.stringify([module, cycle, key]), {
      module: module, cycle: cycle, key: key, value: value, unit: unit, cv: cv
    });
  }

  function retireLive(module) {
    metrics.forEach(function (metric, id) {
      if (metric.cycle === null && (!module || module === metric.module)) { metrics.delete(id); }
    });
  }

  // Empty and skipped cycles do not displace the most recent estimates.
  function rememberResult(result) {
    if (!result.metrics.length) { return; }
    var cycle = result.cycle ?? 0;
    var cycles = new Set([cycle]);
    metrics.forEach(function (row) {
      if (row.cycle !== null) { cycles.add(row.cycle); }
    });
    if (cycles.size > 2) {
      var oldest = Math.min(...cycles);
      if (oldest === cycle) { return; }
      metrics.forEach(function (row, id) {
        if (row.cycle === oldest) { metrics.delete(id); }
      });
    }
    result.metrics.forEach(function (metric) {
      storeMetric(result.module.id, cycle, metric.key, metric.value, metric.unit, metric.summary.cv);
    });
  }

  // Never accumulate a queue of samples in a throttled background tab.
  function scheduleMetrics() {
    if (metricsTimer === null) { metricsTimer = setTimeout(renderMetrics, 100); }
  }

  function renderMetrics() {
    if (metricsTimer !== null) {
      clearTimeout(metricsTimer);
      metricsTimer = null;
    }
    var body = $("metrics");
    if (!body) { return; }
    var rows = document.createDocumentFragment();
    if (metrics.size === 0) {
      var empty = document.createElement("tr");
      var cell = document.createElement("td");
      cell.colSpan = 6;
      cell.style.color = "var(--dim)";
      cell.textContent = "No results yet.";
      empty.appendChild(cell);
      body.replaceChildren(empty);
      return;
    }
    Array.from(metrics.values())
      .sort(function (a, b) { return a.key.localeCompare(b.key); })
      .forEach(function (metric) {
        var row = document.createElement("tr");
        // textContent throughout: metric keys and units come from the agent,
        // but building DOM nodes rather than HTML strings keeps injection
        // structurally impossible.
        [metric.module, metric.cycle ?? "live", metric.key, Number(metric.value.toPrecision(5)), metric.unit,
         metric.cv === null || metric.cv === undefined ? "—" : fmt(metric.cv * 100, 1) + " %"]
          .forEach(function (value, index) {
            var cell = document.createElement("td");
            if (index === 1 && metric.cycle === null) { cell.className = "live"; }
            if (index === 3 || index === 5) { cell.className = "num"; }
            cell.textContent = value;
            row.appendChild(cell);
          });
        rows.appendChild(row);
      });
    body.replaceChildren(rows);
  }

  function missingScores() {
    setText("s-total", "—");
    setText("s-label", "Total");
    setText("s-categories", "Live scores unavailable. Check the saved report for the final result.");
  }

  function withholdScores() {
    setText("s-label", "Total");
    setText("s-total", "—");
    setText("s-categories", "Scores withheld. Measurements are for diagnosis only.");
  }

  function renderScores(event) {
    setText("s-total", fmt(event.total, 0));
    var container = $("s-categories");
    if (!container) { return; }
    container.innerHTML = "";
    event.categories.forEach(function (category) {
      var tile = document.createElement("div");
      tile.className = "tile";
      var key = document.createElement("div");
      key.className = "k";
      key.textContent = category.label;
      var value = document.createElement("div");
      value.className = "v";
      value.textContent = fmt(category.score, 0);
      tile.appendChild(key);
      tile.appendChild(value);
      container.appendChild(tile);
    });
    if (event.uncalibrated) {
      var banner = $("calibration");
      if (banner) { banner.hidden = false; }
    }
  }

  // --- wire up -------------------------------------------------------------------

  document.addEventListener("DOMContentLoaded", function () {
    $("check").addEventListener("click", checkPlan);
    $("profile").addEventListener("change", function () { resetPreview(); setState("idle"); });
    $("ack").addEventListener("change", controls);
    $("start").addEventListener("click", start);
    $("cancel").addEventListener("click", cancel);
    bootstrap();
  });
})();
