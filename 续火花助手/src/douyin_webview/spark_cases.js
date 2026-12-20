// Run the patched function on real, laid-out DOM. All image URLs are local data.
const fixture = document.createElement('div');
const shadow = fixture.attachShadow({mode: 'open'});
document.body.append(fixture);
const pixel = 'data:image/gif;base64,R0lGODlhAQABAAD/ACwAAAAAAQABAAACADs=';
const image = (name, size = 16) =>
  '<img width="' + size + '" height="' + size + '" src="' + pixel + '#' + name + '">';
const gradient = '<svg width="16" height="18"><defs><linearGradient id="g"><stop stop-color="#639"/></linearGradient></defs><path fill="url(#g)"/></svg>';
const flame = '<svg width="14" height="16"><path fill="#fe6a18"/></svg>';
const row = document.createElement('div');
const css = document.createElement('style');
css.textContent = '.computed { background-image:url("' + pixel + '#gray_normal.png") }';
shadow.append(css, row);
const result = {passed: 0, failed: []};
function check(name, body, expected) {
  row.innerHTML = body;
  const actual = hasSparkMark(row);
  if (actual === expected) result.passed++;
  else result.failed.push({name, expected, actual});
}
const header = html => '<div class="conversationConversationItemtitle"><span>好友</span>' + html + '</div>';
try {
  check('original img', image('fire.png'), true);
  check('original aria', '<svg aria-label="Huo"></svg>', true);
  for (const mark of ['🔥', '火花', '⚡']) check(mark, '好友 ' + mark, true);
  check('title', '<i title="连续聊天"></i>', true);
  check('alt', '<img alt="密友" width="16" height="16">', true);
  check('aria', '<span aria-label="续火"></span>', true);
  check('class', '<span class="intimateIcon"></span>', true);
  check('inline', '<i style="background-image:url(' + pixel + '#lit_normal.webp)"></i>', true);
  check('computed', '<i class="computed"></i>', true);
  check('computed badge', '<i class="badge computed"></i>', true);
  check('background avatar', '<div style="width:40px;height:40px" class="computed"></div>', false);
  check('gradient + 18', header(gradient + '<span>18</span>'), true);
  check('beside nickname', '<span class="accountName">好友</span><span>' + gradient + '18</span>', true);
  check('streak badge', '<span class="badge" title="连续聊天"></span>', true);
  check('flame only', header(flame), true);
  check('stop', header('<svg width="8" height="8"><stop stop-color="#f9a"/></svg>'), true);
  check('use', header('<svg width="32" height="32"><use style="fill:#9b27ff"/></svg>'), true);
  check('small img + days', header(image('opaque') + ' 18 '), true);
  check('wrapped img + days', header('<i>' + image('opaque') + '</i><span>9999</span>'), true);
  check('unread + time', header('<b class="unread-count">5</b><time>20:30</time>'), false);
  check('preview + mute', header('<i data-e2e="mute">' + gradient + '</i>') +
    '<div class="preview">明天 8 点见</div>', false);
  check('avatar', header(image('fire.png', 34) + '18'), false);
  check('avatar wrapper', '<span class="avatar">' + image('huo') + '</span>', false);
  check('muted aria', header(flame.replace('<svg ', '<svg aria-label="Muted" ')), false);
  check('small preview', '<span class="lastMessage">' + gradient + '8</span>', false);
  check('outside title', '<div>' + gradient + '<span>18</span></div>', false);
  check('neutral svg', header('<svg width="16" height="16"><path fill="#707070"/></svg>18'), false);
  for (const size of [7, 33, 40]) check('size ' + size, header(image('opaque', size) + '18'), false);
  for (const text of ['0', '10000', '12:30', '昨天', '明天 8 点见']) {
    check('non-day ' + text, header(image('opaque') + '<b>' + text + '</b>'), false);
  }
  for (const type of ['unread', 'badge', 'count', 'dot', 'time', 'preview', 'message', 'lastMessage']) {
    check('invalid neighbour ' + type, header(image('opaque') + '<b class="' + type + '">5</b>'), false);
  }
  for (const type of ['unread', 'badge', 'count', 'dot', 'mute', 'silent', 'disturb', 'pin', 'top', 'arrow', 'avatar']) {
    check('excluded ' + type, header('<span data-e2e="' + type + '">' + flame + '5</span>'), false);
  }
  return result;
} finally {
  fixture.remove();
}
