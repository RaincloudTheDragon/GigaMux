// KWin script for GigaMux minimize-to-tray. tray.rs appends a call to watchMain or setHidden before loading it into KWin.
/* global workspace, callDBus, QTimer */

const PATH = "/org/gigamux/Tray";
const IFACE = "org.gigamux.Tray";

function isMain(w, pid) {
  return w.pid === pid && w.captionNormal === "GigaMux";
}

// Hide or restore every GigaMux window, including its taskbar, switcher, and pager entries.
function apply(pid, hidden) {
  workspace.windowList().forEach(function (w) {
    if (w.pid !== pid || !(w.normalWindow || w.dialog)) return;
    w.skipTaskbar = hidden;
    w.skipSwitcher = hidden;
    w.skipPager = hidden;
    if (w.minimized !== hidden) w.minimized = hidden;
  });
}

// Long-lived watcher: mirror the main window's minimized state and report it to GigaMux.
function watchMain(pid, svc, name) {
  const watched = [];
  function report(minimized) {
    apply(pid, minimized);
    callDBus(svc, PATH, IFACE, "Minimized", minimized);
  }
  function watch(w) {
    if (!isMain(w, pid) || watched.indexOf(w) >= 0) return;
    watched.push(w);
    w.minimizedChanged.connect(function () {
      report(w.minimized);
    });
    if (w.minimized) report(true);
  }
  workspace.windowList().forEach(watch);
  workspace.windowAdded.connect(function (w) {
    if (w.pid !== pid) return;
    watch(w);
    w.captionNormalChanged.connect(function () {
      watch(w);
    });
  });
  // Unload ourselves if GigaMux exits without cleaning up.
  const timer = new QTimer();
  timer.interval = 5000;
  timer.timeout.connect(function () {
    callDBus("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "NameHasOwner", svc, function (alive) {
      if (!alive) callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", name);
    });
  });
  timer.start();
}

// One-shot command from the tray icon.
function setHidden(pid, hidden) {
  apply(pid, hidden);
  if (hidden) return;
  workspace.windowList().forEach(function (w) {
    if (isMain(w, pid)) {
      workspace.activeWindow = w;
      workspace.raiseWindow(w);
    }
  });
}
