'use strict';
(function () {
  const callbacks = new Set();
  const queue = [];
  let ready = false;

  function invoke(method, args) {
    return window.__TAURI__.core.invoke('ui_invoke', { method, args: args || {} });
  }
  function deliver(payload) {
    for (const cb of callbacks) {
      try { cb(payload); } catch (err) { console.error('界面事件处理失败', err); }
    }
  }
  function flush() {
    if (!ready || !callbacks.size) return;
    for (const payload of queue.splice(0)) deliver(payload);
  }
  function onEvent(cb) {
    callbacks.add(cb);
    flush();
  }
  window.dsx = Object.freeze({ invoke, onEvent });

  // 先订阅再取快照。Rust 在收到请求前缓存事件，请求后到达的实时事件排在快照后。
  window.__TAURI__.event.listen('dsx-ui', function (event) {
    if (ready && callbacks.size) deliver(event.payload);
    else queue.push(event.payload);
  }).then(function (unlisten) {
    window.addEventListener('pagehide', unlisten, { once: true });
    return invoke('getRecentLogs');
  }).then(function (snapshot) {
    queue.unshift(...snapshot.logs, ...snapshot.pendingEvents);
  }).catch(function (err) {
    queue.push({ type: 'log', level: 'error', message: '界面事件同步失败 ' + err });
  }).finally(function () {
    ready = true;
    flush();
  });
})();
