function hasSparkMark(itemEl) {
  if (!itemEl) return false;
  try {
    if (/🔥|火花|⚡/.test(itemEl.innerText || itemEl.textContent || '')) return true;

    const mark = /streak|continuous|intimate|spark|flame|fire|huohua/i;
    const asset = /fire|spark|flame|huohua|streak|lit_normal|gray_normal/i;
    const background = /url\([^)]*(?:fire|spark|flame|huohua|streak|lit_normal|gray_normal)/i;
    const excluded = /unread|mute|silent|disturb|pin|top|arrow|avatar|preview|last[-_]?message|snippet|subtitle|timestamp|time\b|(?:^|[-_\s])(?:msg|message)(?:[-_]?text)?\b/i;
    const counter = /badge|(?<!ac)count|dot/i;
    const title = /nick|name|title|header|heading/i;
    const role = el => (el.getAttribute('class') || '') + ' ' + (el.getAttribute('data-e2e') || '');

    // Only the immediate neighbour can provide days. Never search the row's
    // combined text, which also contains the unread count, clock and preview.
    function days(node, direction) {
      let n = node[direction];
      while (n && (n.nodeType === 8 || (n.nodeType === 3 && !n.textContent.trim()))) n = n[direction];
      if (!n || !/^[1-9]\d{0,3}$/.test(n.textContent.trim())) return false;
      if (n.nodeType === 3) return true;
      for (const part of [n, ...n.querySelectorAll('*')]) {
        const kind = role(part);
        if (excluded.test(kind) || counter.test(kind) || title.test(kind) || part.localName === 'time') return false;
      }
      return true;
    }

    function flame(svg) {
      if (svg.querySelector('linearGradient')) return true;
      for (const part of svg.querySelectorAll('path, stop, use')) {
        for (const attr of ['fill', 'stroke', 'stop-color', 'style']) {
          if (/#(?:ff|fe|fa|f9|f8|e9|d9|9b|8b)[\da-f]{1,6}\b/i.test(part.getAttribute(attr) || '')) return true;
        }
      }
      return false;
    }

    function scan(el, inTitle) {
      const kind = role(el);
      const label = ['title', 'alt', 'aria-label'].map(key => el.getAttribute(key) || '').join(' ');
      const tag = el.localName;
      const icon = tag === 'img' || tag === 'svg';
      // Reject the entire subtree, including anonymous icons inside a mute or unread wrapper.
      if (el !== itemEl && (tag === 'time' || excluded.test(kind) ||
          /免打扰|静音|未读|头像|置顶|unread|mute|silent|disturb|avatar/i.test(label))) return false;
      const box = icon && el.getBoundingClientRect();
      // An SVG without dimensions gets a 300×150 viewport, and a missing bitmap
      // can lay out its alt text wider than the icon. Neither is an avatar.
      if (icon && box.width >= 34 && box.height >= 34 && (tag === 'img' || box.width === box.height)) return false;
      if (/火花|连续聊天|密友|续火/.test(label) || mark.test(el.getAttribute('class'))) return true;
      if (icon) {
        const src = el.currentSrc || el.getAttribute('src') || '';
        if (asset.test(src) || /huo/i.test(src) || /fire|spark|flame|huo/i.test(kind + ' ' + label)) return true;
      }
      if (background.test(el.style.backgroundImage) || background.test(getComputedStyle(el).backgroundImage)) {
        const rect = box || el.getBoundingClientRect();
        if (rect.width < 34 || rect.height < 34) return true;
      }
      if (el !== itemEl && counter.test(kind)) return false;

      // The badge can be a sibling immediately following the nickname.
      inTitle = inTitle || title.test(kind) || /^h[1-6]$/.test(tag) ||
        (el !== itemEl && el.previousElementSibling && title.test(role(el.previousElementSibling)));
      if (icon) {
        if (!inTitle || box.width < 8 || box.height < 8 || box.width > 32 || box.height > 32) return false;
        // A flame palette/gradient is sufficient in a clean title. For opaque
        // bitmap names require a day count beside the image or its sole wrapper.
        if (tag === 'svg') return flame(el);
        const adjacent = node => days(node, 'nextSibling') || days(node, 'previousSibling');
        return adjacent(el) || (el.parentElement.childElementCount === 1 &&
          el.parentElement !== itemEl && adjacent(el.parentElement));
      }
      for (const child of el.children) {
        if (scan(child, inTitle)) return true;
      }
      return false;
    }
    return scan(itemEl, false);
  } catch (_) { return false; }
}
