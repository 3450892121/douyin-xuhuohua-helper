// Only these non-sending actions are accepted on the native → page message channel.
window.chrome.webview.addEventListener('message', async ({data}) => {
  if (!data || data.document !== window.__dshDocument) return;
  try {
    if (data.action === 'extract_qr' || data.action === 'ensure_login') {
      await window.DouyinAuto.openLoginModalOnce();
      const before = qrReports;
      const image = window.DouyinAuto.extractQrCode();
      // Explicit actions may re-use a DOM image suppressed by the polling deduplicator.
      if (image && before === qrReports) window.AndroidBridge.onQrCodeReady(image, '');
      window.__dshQrMiss = !image && data.action === 'extract_qr' ? data.key : null;
    } else if (data.action === 'parse_friends' && data.key) {
      const reply = value => post({name: 'parseResult', args: [value, data.key]});
      if (window.__dshReading) return reply('[]');
      window.__dshReading = true;
      let result = '[]';
      try {
        result = await window.DouyinAuto.parseFriendList({}) || '[]';
      } finally {
        window.__dshReading = false;
        reply(result);
      }
    }
  } catch (err) {
    window.AndroidBridge.onError('command', String(err));
  }
});
