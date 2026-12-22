// Dashboard behavior: toasts, the confirm dialog, chart crosshairs, dismissable run output.
(function () {
  "use strict";

  // ---- toasts (server sends HX-Trigger: {"toast": {"msg", "kind"}}) ----
  function toast(msg, kind) {
    var box = document.getElementById("toasts");
    if (!box || !msg) return;
    var t = document.createElement("div");
    t.className = "toast " + (kind || "ok");
    t.setAttribute("role", "status");
    t.textContent = msg;
    box.appendChild(t);
    setTimeout(function () { t.classList.add("hide"); }, 4200);
    setTimeout(function () { t.remove(); }, 4600);
  }
  document.addEventListener("toast", function (e) {
    var d = e.detail || {};
    toast(d.msg, d.kind);
  });
  document.addEventListener("htmx:responseError", function (e) {
    var s = e.detail.xhr ? e.detail.xhr.status : 0;
    if (s !== 401) toast("Request failed (" + s + ")", "err");
  });
  document.addEventListener("htmx:sendError", function () {
    toast("Can't reach the server", "err");
  });

  // ---- confirm dialog for hx-confirm ----
  document.addEventListener("htmx:confirm", function (e) {
    if (!e.detail.question) return;
    var dlg = document.getElementById("confirm-dialog");
    if (!dlg || typeof dlg.showModal !== "function") return;
    e.preventDefault();
    var elt = e.detail.elt;
    var ok = dlg.querySelector("[data-confirm-ok]");
    dlg.querySelector("[data-confirm-title]").textContent = elt.getAttribute("data-confirm-title") || "Are you sure?";
    dlg.querySelector("[data-confirm-body]").textContent = e.detail.question;
    ok.textContent = elt.getAttribute("data-confirm-ok") || "Confirm";
    ok.className = "btn " + (elt.hasAttribute("data-confirm-danger") ? "btn-danger-solid" : "btn-primary");
    var cancel = dlg.querySelector("[data-confirm-cancel]");
    function done(go) {
      ok.removeEventListener("click", onOk);
      cancel.removeEventListener("click", onCancel);
      dlg.removeEventListener("close", onCancel);
      if (dlg.open) dlg.close();
      if (go) e.detail.issueRequest(true);
    }
    function onOk() { done(true); }
    function onCancel() { done(false); }
    ok.addEventListener("click", onOk);
    cancel.addEventListener("click", onCancel);
    dlg.addEventListener("close", onCancel);
    dlg.showModal();
    cancel.focus();
  });

  // ---- ticker: keep scrolling smoothly across price refreshes ----
  var tickerTime = null;
  document.addEventListener("htmx:beforeSwap", function (e) {
    if (!e.detail.target.classList.contains("ticker")) return;
    var t = e.detail.target.querySelector(".ticker-track");
    var a = t && t.getAnimations ? t.getAnimations()[0] : null;
    tickerTime = a ? a.currentTime : null;
  });
  document.addEventListener("htmx:afterSwap", function (e) {
    if (!e.detail.target.classList.contains("ticker") || tickerTime === null) return;
    var t = e.detail.target.querySelector(".ticker-track");
    var a = t && t.getAnimations ? t.getAnimations()[0] : null;
    if (a) a.currentTime = tickerTime;
  });

  // ---- dismiss run output ----
  document.addEventListener("click", function (e) {
    var b = e.target.closest("[data-dismiss]");
    if (b) {
      var t = b.closest(".term");
      if (t) t.remove();
    }
  });

  // ---- chart crosshair ----
  function data(el) {
    if (!el._d) {
      try { el._d = JSON.parse(el.getAttribute("data-chart")); } catch (_) { el._d = null; }
    }
    return el._d;
  }
  function fmt(v, u) {
    if (v === null || v === undefined) return "—";
    if (u === "pct") return (v >= 0 ? "+" : "") + v.toFixed(2) + "%";
    return v.toLocaleString(undefined, { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  }
  function hide(el) {
    el.querySelectorAll(".xh, .xh-dot").forEach(function (n) { n.setAttribute("visibility", "hidden"); });
    el.querySelector(".tip").hidden = true;
  }
  function move(el, clientX) {
    var d = data(el);
    var svg = el.querySelector("svg");
    if (!d || !svg) return;
    var g = d.g, n = d.d.length;
    var r = svg.getBoundingClientRect();
    var scale = r.width / g.w;
    var sx = (clientX - r.left) / scale;
    var i = Math.round((sx - g.x0) / (g.x1 - g.x0) * (n - 1));
    if (i < 0 || i >= n) { hide(el); return; }
    var x = g.x0 + i * (g.x1 - g.x0) / (n - 1);
    var y = function (v) { return g.y0 + (g.hi - v) / (g.hi - g.lo) * (g.y1 - g.y0); };
    var xh = svg.querySelector(".xh");
    xh.setAttribute("x1", x); xh.setAttribute("x2", x); xh.setAttribute("visibility", "visible");
    var dots = svg.querySelectorAll(".xh-dot");
    var rows = "";
    d.s.forEach(function (s, k) {
      var v = s.v[i];
      var dot = dots[k];
      if (dot) {
        if (v === null || v === undefined || s.lo) dot.setAttribute("visibility", "hidden");
        else { dot.setAttribute("cx", x); dot.setAttribute("cy", y(v)); dot.setAttribute("visibility", "visible"); }
      }
      var color = s.lo ? "var(--accent)" : getComputedStyle(el).getPropertyValue("--" + s.c).trim();
      rows += '<div class="tip-r"><i style="--c:' + (color || "currentColor") + '"></i><span></span><b></b></div>';
    });
    var tip = el.querySelector(".tip");
    tip.innerHTML = '<div class="tip-d"></div>' + rows;
    tip.querySelector(".tip-d").textContent = d.d[i];
    var rs = tip.querySelectorAll(".tip-r");
    d.s.forEach(function (s, k) {
      rs[k].querySelector("span").textContent = s.n;
      rs[k].querySelector("b").textContent = s.lo ? fmt(s.lo[i], d.u) + " to " + fmt(s.v[i], d.u) : fmt(s.v[i], d.u);
    });
    tip.hidden = false;
    var px = x * scale;
    var left = px + 14;
    if (left + tip.offsetWidth > r.width) left = px - tip.offsetWidth - 14;
    tip.style.left = Math.max(0, left) + "px";
  }
  document.addEventListener("pointermove", function (e) {
    var el = e.target.closest && e.target.closest(".chart");
    document.querySelectorAll(".chart .tip:not([hidden])").forEach(function (t) {
      var c = t.closest(".chart");
      if (c !== el) hide(c);
    });
    if (el) move(el, e.clientX);
  });
  document.addEventListener("pointerleave", function () {
    document.querySelectorAll(".chart").forEach(hide);
  });
})();
