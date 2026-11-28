const $ = (id) => document.getElementById(id);
const API = 'http://127.0.0.1:18765';

function guessName(u) {
  try {
    const p = new URL(u).pathname.split('/').filter(Boolean).pop() || '';
    return decodeURIComponent(p);
  } catch (_) { return ''; }
}

async function ping() {
  try {
    const r = await fetch(`${API}/api/tasks`, { cache: 'no-store' });
    const ok = r.ok;
    $('dot').className = 'dot ' + (ok ? 'on' : '');
    $('hint').textContent = ok ? '下载器已连接' : '下载器未启动';
    $('hint').className = 'hint ' + (ok ? 'ok' : 'bad');
  } catch (_) {
    $('dot').className = 'dot';
    $('hint').textContent = '下载器未启动';
    $('hint').className = 'hint bad';
  }
}

async function init() {
  await ping();
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (tab?.url && /^https?:/.test(tab.url)) $('url').value = tab.url;
  const cfg = await chrome.storage.local.get({ auto: false, conns: 8 });
  $('auto').checked = cfg.auto;
  $('conns').value = String(cfg.conns);
  $('url').addEventListener('input', () => {
    if (!$('name').value) $('name').placeholder = guessName($('url').value) || '自动识别';
  });
  $('auto').addEventListener('change', (e) => chrome.storage.local.set({ auto: e.target.checked }));
  $('conns').addEventListener('change', (e) => chrome.storage.local.set({ conns: Number(e.target.value) }));
  $('go').addEventListener('click', submit);
}

async function submit() {
  const url = $('url').value.trim();
  if (!/^(http|https|ftp):\/\//.test(url)) {
    $('hint').textContent = '请输入 http / https / ftp 链接';
    $('hint').className = 'hint bad';
    return;
  }
  $('go').disabled = true;
  $('go').textContent = '正在交给 QW…';
  const name = $('name').value.trim() || guessName(url);
  const conns = Number($('conns').value);
  chrome.runtime.sendMessage({ type: 'add', url, name, conns, kind: 'http' }, (res) => {
    $('go').disabled = false;
    $('go').textContent = '开始下载';
    if (res?.ok) {
      $('hint').textContent = `已加入任务 #${res.id}`;
      $('hint').className = 'hint ok';
      setTimeout(() => window.close(), 900);
    } else {
      $('hint').textContent = '下载器没响应，请先启动 QW';
      $('hint').className = 'hint bad';
    }
  });
}

init();
