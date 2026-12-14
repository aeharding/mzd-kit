/* SPDX-License-Identifier: GPL-3.0-or-later */
/* mzd-boot Phase 4: Stock Mazda Connect Gen-1 Native OEM Opera Dialog3Ctrl USB Prompt.
 *
 * Strictly ES5 (Mazda Stock Opera 12 compatible), Commander-knob AND touchscreen native:
 * - Never interrupts safety contexts (backupparking / Reverse camera, phone, mobile911).
 * - If Stock CarPlay or Android Auto is in foreground, brings Opera forward cleanly via
 *   `Global.IntentHome` / `Global.GoBack` before showing the native OEM `Dialog3Ctrl`.
 * - Locked 3-button copy: `<Name> on USB` -> `Cancel` (default focus 0) · `Try` · `Install`.
 * - 2-step `Cancel`-default confirm on `Install` (`Install <Name>?`) -> calm full-screen
 *   blocking `Installing <Name>...` / `Do not turn off the car.` progress screen.
 * - Co-resident with Open Connect (uses private `window.__mzdBootPrompt`, never modifies
 *   `window.OpenConnect` or Settings).
 */
(function (win, doc) {
  "use strict";

  var cfg = win.__mzdBootPromptCfg;
  if (!cfg || typeof cfg.token !== "string" || !/^[a-f0-9]{32}$/.test(cfg.token)) {
    return;
  }
  var port = Number(cfg.port);
  if (!isFinite(port) || port < 1024 || port > 65535) {
    return;
  }

  var token = cfg.token;
  var osName =
    typeof cfg.osName === "string" && cfg.osName.length > 0 ? cfg.osName : "<unnamed>";
  var allowInstall = cfg.allowInstall !== false;
  var promptMode = cfg.mode === "resume" ? "resume" : "usb";
  var resumeOp = cfg.resumeOp === "uninstall" ? "uninstall" : "install";
  var installMode = typeof cfg.installMode === "string" ? cfg.installMode : "default";
  var baseUrl = "http://127.0.0.1:" + String(Math.floor(port));
  var own = Object.prototype.hasOwnProperty;

  // Cancel any superseded mzd-boot prompt instance cleanly before taking ownership.
  if (win.__mzdBootPrompt && typeof win.__mzdBootPrompt.close === "function") {
    try {
      win.__mzdBootPrompt.close("replaced");
    } catch (e) {}
  }

  var SAFETY_APP = /^(backupparking|phone|mobile911)$/;
  var PROJECTION_APP = /^(carplay|androidauto)$/;
  var VUI_BUSY = /^(Playing Prompt|Listening|Processing|Playing Terminating Prompt)$/;

  var dead = false;
  var busy = false;
  var stage = promptMode === "resume" ? "resume" : "choose"; // choose | confirm | resume | progress | notice
  var activeDialog = null;
  var activeRestores = [];
  var wakeTimer = null;
  var pingTimer = null;
  var reclaimCount = 0;
  var lastReclaim = 0;
  var noticeTitle = "";
  var noticeText = "";
  var noticeHoldUntil = 0;
  var ERROR_NOTICE_HOLD_MS = 5000;
  var activeProgressTitle = "";
  var activeProgressSub = "";
  var missedPings = 0;
  var rebooting = false;
  var sessionDead = false;
  var pendingXhr = null;

  function getFw() {
    return win.framework || null;
  }

  function currentApp(fw) {
    try {
      return typeof fw.getCurrentApp === "function" ? String(fw.getCurrentApp() || "") : "";
    } catch (e) {
      return "";
    }
  }

  function topFocusId(fw) {
    try {
      if (fw._focusStack && fw._focusStack[0] && fw._focusStack[0].id) {
        return String(fw._focusStack[0].id);
      }
    } catch (e) {}
    return "";
  }

  function isSafetyActive(fw) {
    var app = currentApp(fw);
    var top = topFocusId(fw);
    return SAFETY_APP.test(app) || SAFETY_APP.test(top);
  }

  function isProjectionActive(fw) {
    var app = currentApp(fw);
    var top = topFocusId(fw);
    return PROJECTION_APP.test(app) || PROJECTION_APP.test(top) || !fw._browserShown;
  }

  function isVehicleMoving(fw) {
    var common = fw && fw.common;
    if (!common) {
      return false;
    }
    return !!(common._isVehicleInMotion || common._atSpeed);
  }

  function isOperaEligible(fw) {
    if (!fw || !fw.common || !fw._currTmpltInstance) {
      return false;
    }
    var common = fw.common;
    if (!fw._browserShown || fw._frameworkState !== fw._FWK_STATE_IDLE) {
      return false;
    }
    if (isSafetyActive(fw) || isProjectionActive(fw)) {
      return false;
    }
    if (common._vuiHelpDialog || common._vuiExamplesDialog || VUI_BUSY.test(String(common._cachedVuiState || ""))) {
      return false;
    }
    if (common._openConnectDialog || common._openConnectOperation) {
      return false;
    }
    if (doc && doc.querySelector && doc.querySelector(".Dialog3Ctrl_Style19_NoTemplateInstance")) {
      return false;
    }
    return true;
  }

  function tryBringOperaForward(fw) {
    if (!fw || isSafetyActive(fw) || !isProjectionActive(fw)) {
      return false;
    }
    if (typeof fw.sendEventToMmui !== "function") {
      return false;
    }
    var now = Date.now();
    if (reclaimCount >= 4) {
      return false;
    }
    if (lastReclaim > 0 && now - lastReclaim < 1000) {
      return true;
    }
    if (win.ocCarPlay && typeof win.ocCarPlay.cancel === "function") {
      try {
        win.ocCarPlay.cancel();
      } catch (e) {}
    }
    reclaimCount += 1;
    lastReclaim = now;
    try {
      // Alternate IntentHome / GoBack so both CarPlay and Android Auto exit cleanly to Opera.
      var ev = reclaimCount % 2 === 1 ? "Global.IntentHome" : "Global.GoBack";
      fw.sendEventToMmui("common", ev);
    } catch (e) {
      return false;
    }
    return true;
  }

  function destroyActiveDialog() {
    var fw = getFw();
    var dlg = activeDialog;
    activeDialog = null;
    while (activeRestores.length > 0) {
      var fn = activeRestores.pop();
      try {
        fn();
      } catch (e) {}
    }
    if (dlg && fw && typeof fw.destroyControl === "function") {
      try {
        fw.destroyControl(dlg);
      } catch (e) {}
    }
  }

  function cleanup(reason) {
    if (dead) {
      return;
    }
    dead = true;
    clearTimeout(wakeTimer);
    clearInterval(pingTimer);
    wakeTimer = null;
    pingTimer = null;
    if (pendingXhr) {
      try {
        pendingXhr.abort();
      } catch (e) {}
      pendingXhr = null;
    }
    destroyActiveDialog();
    if (win.__mzdBootPrompt === api) {
      try {
        delete win.__mzdBootPrompt;
      } catch (e) {
        win.__mzdBootPrompt = null;
      }
    }
    if (reason === "cancel") {
      sendSimpleGet("/choose?t=" + token + "&a=cancel&m=0", null);
    }
  }

  function sendSimpleGet(path, callback) {
    var XHR = win.XMLHttpRequest;
    if (typeof XHR !== "function") {
      if (callback) {
        callback(null);
      }
      return;
    }
    var xhr = new XHR();
    var settled = false;
    var timer = setTimeout(function () {
      if (settled) {
        return;
      }
      settled = true;
      try {
        xhr.abort();
      } catch (e) {}
      if (pendingXhr === xhr) {
        pendingXhr = null;
      }
      if (callback) {
        callback(null);
      }
    }, 8000);

    xhr.onreadystatechange = function () {
      if (xhr.readyState !== 4 || settled) {
        return;
      }
      settled = true;
      clearTimeout(timer);
      if (pendingXhr === xhr) {
        pendingXhr = null;
      }
      var parsed = null;
      if (xhr.status === 200 && typeof xhr.responseText === "string") {
        try {
          parsed = JSON.parse(xhr.responseText);
        } catch (e) {
          parsed = null;
        }
      }
      if (callback) {
        callback(parsed);
      }
    };
    try {
      xhr.open("GET", baseUrl + path, true);
      pendingXhr = xhr;
      xhr.send(null);
    } catch (e) {
      settled = true;
      clearTimeout(timer);
      if (pendingXhr === xhr) {
        pendingXhr = null;
      }
      if (callback) {
        callback(null);
      }
    }
  }

  function replaceProp(obj, key, fn) {
    var hadOwn = own.call(obj, key);
    var prev = obj[key];
    obj[key] = fn;
    activeRestores.push(function () {
      if (obj[key] === fn) {
        if (hadOwn) {
          obj[key] = prev;
        } else {
          delete obj[key];
        }
      }
    });
    return prev;
  }

  function openDialog(fw, title, text, buttons, progressMode, onDone) {
    if (dead || activeDialog || !isOperaEligible(fw)) {
      return false;
    }
    var common = fw.common;
    var host = fw._currTmpltInstance;

    function stillEligible() {
      return !dead && fw._currTmpltInstance === host && fw._browserShown && !isSafetyActive(fw);
    }

    var props;
    if (progressMode) {
      props = {
        contentStyle: "style27",
        fullScreen: true,
        text1: title,
        text2: text,
        meter: {
          meterType: "indeterminate",
          meterPath: "common/images/IndeterminateMeter_2.png"
        }
      };
    } else {
      props = {
        contentStyle: "style02",
        titleStyle: "titleStyle01",
        title: title,
        text1: text,
        initialFocus: 0,
        buttonConfig: buttons,
        defaultSelectCallback: function (ctrl, appData) {
          if (ctrl !== dlg) {
            return;
          }
          if (!stillEligible()) {
            finish("suspend");
            return;
          }
          for (var k in buttons) {
            if (own.call(buttons, k) && buttons[k] && buttons[k].appData === appData) {
              finish(appData);
              return;
            }
          }
        }
      };
    }

    var dlg = fw.instantiateControl("system", doc.body, "Dialog3Ctrl", props);
    if (!dlg) {
      return false;
    }
    activeDialog = dlg;
    if (dlg.divElt && dlg.divElt.classList) {
      dlg.divElt.classList.add("Dialog3Ctrl_Style19_NoTemplateInstance");
      dlg.divElt.classList.add("Transitions_fadeIn_0_200");
    }
    if (progressMode && dlg.divElt && dlg.divElt.style) {
      dlg.divElt.style.top = "0px";
    }

    var finished = false;
    function finish(action) {
      if (finished || activeDialog !== dlg) {
        return;
      }
      finished = true;
      destroyActiveDialog();
      if (onDone) {
        onDone(action);
      }
    }

    var prevInput = replaceProp(common, "handleControllerEvent", function (event, first) {
      if (!stillEligible()) {
        finish("suspend");
        return typeof prevInput === "function" ? prevInput.apply(this, arguments) : undefined;
      }
      if (progressMode) {
        if (/^(touchActive|controllerActive|cw|ccw|lostFocus|(?:goBack|select|left|right|up|down)(?:Start|Hold)?)$/.test(event)) {
          return;
        }
        finish("suspend");
        return typeof prevInput === "function" ? prevInput.apply(this, arguments) : undefined;
      }
      if (event === "goBack") {
        finish("back");
        return;
      }
      if (/^(left|right|up|down)Start$/.test(event)) {
        return;
      }
      if (/^(touchActive|controllerActive|cw|ccw|select|selectStart|left|right|up|down|lostFocus)$/.test(event)) {
        if (!first && typeof dlg.handleControllerEvent === "function") {
          dlg.handleControllerEvent(event);
        }
        return;
      }
      finish("suspend");
      return typeof prevInput === "function" ? prevInput.apply(this, arguments) : undefined;
    });

    var prevTrans = replaceProp(common, "getCommonTransitionData", function () {
      finish("suspend");
      return typeof prevTrans === "function" ? prevTrans.apply(this, arguments) : undefined;
    });

    if (progressMode && doc && typeof doc.addEventListener === "function") {
      var blockTouch = function (ev) {
        if (!stillEligible()) {
          finish("suspend");
          return;
        }
        if (ev && typeof ev.preventDefault === "function") {
          ev.preventDefault();
        }
        if (ev && typeof ev.stopImmediatePropagation === "function") {
          ev.stopImmediatePropagation();
        }
      };
      ["mousedown", "mouseup", "click"].forEach(function (name) {
        doc.addEventListener(name, blockTouch, true);
        activeRestores.push(function () {
          doc.removeEventListener(name, blockTouch, true);
        });
      });
    }

    if (!progressMode && fw.multicontroller && typeof fw.multicontroller.getMode === "function") {
      try {
        dlg.handleControllerEvent(fw.multicontroller.getMode());
      } catch (e) {}
    }
    return true;
  }

  function dispatchChoice(choice, progressTitle, progressSub) {
    if (dead || busy) {
      return;
    }
    var fw = getFw();
    busy = true;
    stage = "progress";
    activeProgressTitle = progressTitle;
    activeProgressSub = progressSub;
    var moving = isVehicleMoving(fw) ? "1" : "0";
    if (fw) {
      openDialog(fw, progressTitle, progressSub, null, true, function () {
        if (!dead && busy && stage === "progress") {
          scheduleWake(150);
        }
      });
    }
    sendSimpleGet("/choose?t=" + token + "&a=" + choice + "&m=" + moving, function (res) {
      if (dead) {
        return;
      }
      if (res && res.ok === true) {
        // Shell backend accepted the action and is now executing Try or Install.
        return;
      }
      busy = false;
      destroyActiveDialog();
      stage = "notice";
      noticeTitle =
        res && typeof res.title === "string" && res.title.length > 0
          ? res.title
          : "Cannot continue";
      noticeText =
        res && typeof res.message === "string" && res.message.length > 0
          ? res.message
          : "Check vehicle state and try again.";
      scheduleWake(50);
    });
  }

  function showStage(fw) {
    if (dead || activeDialog) {
      return;
    }
    if (stage === "choose") {
      var btns = {
        button1: { label: "Cancel", appData: "cancel" },
        button2: { label: "Try", appData: "try" }
      };
      if (allowInstall) {
        btns.button3 = { label: "Install", appData: "install" };
      }
      var body = allowInstall
        ? "Choose how to start " + osName + "."
        : "Start " + osName + " from USB without changing your car.";
      openDialog(fw, osName + " on USB", body, btns, false, function (action) {
        if (dead) {
          return;
        }
        if (action === "cancel" || action === "back") {
          cleanup("cancel");
        } else if (action === "try") {
          dispatchChoice("try", "Starting " + osName + "...", "Do not remove the USB drive.");
        } else if (action === "install" && allowInstall) {
          if (installMode === "live-usb") {
            stage = "confirm";
            scheduleWake(20);
          } else {
            dispatchChoice("install", "Starting installer...", "Do not remove the USB drive.");
          }
        } else {
          scheduleWake(250);
        }
      });
    } else if (stage === "resume") {
      var isUninst = resumeOp === "uninstall";
      var rTitle = isUninst ? "Resume Uninstall?" : "Resume Install?";
      var rBody = isUninst
        ? "Previous uninstall of " + osName + " was interrupted.\nResume now to finish restoring Mazda Connect."
        : "Previous install of " + osName + " was interrupted.\nResume now to finish installing.";
      var rProgTitle = isUninst
        ? "Uninstalling " + osName + "..."
        : "Installing " + osName + "...";
      var rProgSub =
        "Do not turn off the car or remove USB/SD.\nKeep engine running, or press brake / open door every 5 min.";
      openDialog(
        fw,
        rTitle,
        rBody,
        {
          button1: { label: "Cancel", appData: "cancel" },
          button2: { label: "Resume", appData: "resume" }
        },
        false,
        function (action) {
          if (dead) {
            return;
          }
          if (action === "cancel" || action === "back") {
            cleanup("cancel");
          } else if (action === "resume") {
            dispatchChoice("resume", rProgTitle, rProgSub);
          } else {
            scheduleWake(250);
          }
        }
      );
    } else if (stage === "confirm") {
      var cBtns = {
        button1: { label: "Cancel", appData: "back" },
        button2: { label: "Install", appData: "confirm_install" }
      };
      var isFirstPathA = installMode === "path-a-install";
      var cBody = isFirstPathA
        ? "Prepares internal storage and installs " + osName + ".\nOriginal Mazda system stays backed up on USB."
        : "Replaces Mazda Connect at startup.\nOriginal system stays backed up.";
      var pSub = isFirstPathA
        ? "Do not turn off the car or remove USB/SD.\nKeep engine running, or press brake / open door every 5 min."
        : "Do not turn off the car or remove USB/SD.";
      openDialog(
        fw,
        "Install " + osName + "?",
        cBody,
        cBtns,
        false,
        function (action) {
          if (dead) {
            return;
          }
          if (action === "back" || action === "cancel") {
            stage = "choose";
            scheduleWake(20);
          } else if (action === "confirm_install") {
            dispatchChoice("install", "Installing " + osName + "...", pSub);
          } else {
            scheduleWake(250);
          }
        }
      );
    } else if (stage === "notice") {
      openDialog(
        fw,
        noticeTitle,
        noticeText,
        { button1: { label: "OK", appData: "ok" } },
        false,
        function (action) {
          if (dead) {
            return;
          }
          if (sessionDead) {
            // Keep terminal error notices readable for at least ERROR_NOTICE_HOLD_MS (~5 s)
            // against transient Opera focus/suspend glitches while letting explicit OK close cleanly.
            if (action !== "ok" && Date.now() < noticeHoldUntil) {
              scheduleWake(250);
              return;
            }
            cleanup("session_ended");
            return;
          }
          stage = promptMode === "resume" ? "resume" : "choose";
          scheduleWake(20);
        }
      );
    } else if (stage === "progress") {
      openDialog(
        fw,
        activeProgressTitle || "Installing " + osName + "...",
        activeProgressSub || "Do not turn off the car or remove USB/SD.",
        null,
        true,
        function () {
          if (!dead && busy && stage === "progress") {
            scheduleWake(150);
          }
        }
      );
    }
  }

  function scheduleWake(ms) {
    clearTimeout(wakeTimer);
    if (!dead) {
      wakeTimer = setTimeout(wake, ms);
    }
  }

  function wake() {
    if (dead) {
      return;
    }
    var fw = getFw();
    if (!fw) {
      scheduleWake(250);
      return;
    }
    if (isSafetyActive(fw)) {
      scheduleWake(300);
      return;
    }
    if (isProjectionActive(fw)) {
      tryBringOperaForward(fw);
      scheduleWake(250);
      return;
    }
    if (!activeDialog && isOperaEligible(fw)) {
      showStage(fw);
    }
    if (!activeDialog) {
      scheduleWake(250);
    }
  }

  var api = {
    token: token,
    osName: osName,
    close: cleanup
  };
  win.__mzdBootPrompt = api;

  function enterTerminalErrorNotice(title, text) {
    busy = false;
    sessionDead = true;
    stage = "notice";
    noticeTitle =
      typeof title === "string" && title.length > 0 ? title : "Action did not finish";
    noticeText =
      typeof text === "string" && text.length > 0
        ? text
        : "No changes were applied. Check the USB log and try again.";
    noticeHoldUntil = Date.now() + ERROR_NOTICE_HOLD_MS;
    if (pingTimer) {
      clearInterval(pingTimer);
      pingTimer = null;
    }
    destroyActiveDialog();
    scheduleWake(50);
  }

  // Poll shell session liveness even during progress so USB unplug or preflight abort
  // cleanly releases the modal instead of leaving a stuck progress overlay, while latching
  // `rebooting` so Stock init shutdown never flashes a false error dialog.
  pingTimer = setInterval(function () {
    if (dead || rebooting || (stage === "notice" && sessionDead)) {
      return;
    }
    sendSimpleGet("/ping?t=" + token, function (res) {
      if (dead || rebooting || (stage === "notice" && sessionDead)) {
        return;
      }
      if (res && res.ok === true && res.rebooting === true) {
        rebooting = true;
        missedPings = 0;
        return;
      }
      if (res && res.ok === true && res.status === "error") {
        var errObj = res.error && typeof res.error === "object" ? res.error : {};
        var eTitle =
          typeof errObj.title === "string" && errObj.title.length > 0
            ? errObj.title
            : "Action did not finish";
        var eMsg =
          typeof errObj.message === "string" && errObj.message.length > 0
            ? errObj.message
            : "No changes were applied. Check the USB log and try again.";
        var eCode =
          errObj.code !== undefined && errObj.code !== null ? String(errObj.code) : "";
        if (eCode.length > 0 && eMsg.indexOf(eCode) === -1) {
          eMsg = eMsg + " (code " + eCode + ")";
        }
        enterTerminalErrorNotice(eTitle, eMsg);
        return;
      }
      if (res && res.ok === true && res.alive === true) {
        missedPings = 0;
        if (busy && stage === "progress" && res.progress && typeof res.progress.pct === "number") {
          var pPhase = typeof res.progress.phase === "string" ? res.progress.phase : "";
          var pEta = typeof res.progress.eta === "string" && res.progress.eta.length > 0
            ? " · " + res.progress.eta
            : "";
          var pLine = (pPhase ? pPhase + " (" : "(") + String(Math.floor(res.progress.pct)) + "%)" + pEta;
          var caution = res.progress.multiMinute
            ? "Do not turn off the car or remove USB/SD.\nKeep engine running, or press brake / open door every 5 min.\n" + pLine
            : "Do not turn off the car or remove USB/SD.\n" + pLine;
          activeProgressSub = caution;
          if (activeDialog && typeof activeDialog.setText2 === "function") {
            try {
              activeDialog.setText2(caution);
            } catch (e) {}
          }
        }
        return;
      }
      if (busy) {
        missedPings += 1;
        if (missedPings >= 2) {
          enterTerminalErrorNotice(
            "Action did not finish",
            "No changes were applied. Check the USB log and try again."
          );
        }
        return;
      }
      cleanup("session_ended");
    });
  }, 2000);

  wake();
})(window, document);
