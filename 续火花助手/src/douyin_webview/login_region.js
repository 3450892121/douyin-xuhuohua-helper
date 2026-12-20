(function loginRegion(doc, key) {
  if (window.__dshDocument !== doc || window.__dshQrMiss !== key ||
      window.DouyinAuto?.detectLoginState() !== false) return null;
  const qr = '[class*="qrcode" i], [class*="qr-code" i], [class*="qr-wrap" i], [data-e2e*="qrcode" i], img[alt*="二维码"]';
  const cards = 'dialog[open], [role="dialog"], [class*="login-modal" i], [class*="loginmodal" i], [class*="login-card" i], [class*="logincard" i], [class*="login-wrap" i]';
  // Prefer the code itself. Never capture a form containing typed login details.
  for (const selector of [qr, cards]) {
    for (const el of document.querySelectorAll(selector)) {
      if (selector === cards && !/扫码|二维码|登录|登錄|log in/i.test(el.innerText)) continue;
      if ([...el.querySelectorAll('input, textarea')].some(input => input.value)) continue;
      const r = el.getBoundingClientRect();
      if (r.width < 96 || r.height < 96 || r.left < 0 || r.top < 0 ||
          r.right > innerWidth || r.bottom > innerHeight ||
          r.width * r.height > innerWidth * innerHeight * 0.8) continue;
      if (!el.checkVisibility({checkOpacity: true, checkVisibilityCSS: true}) ||
          !el.contains(document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2))) continue;
      return [r.left, r.top, r.right, r.bottom, innerWidth, innerHeight];
    }
  }
  return null;
})
