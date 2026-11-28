// QW 下载器浏览器桥：把链接交给本地 18765 端口的 Rust 引擎。
const API = 'http://127.0.0.1:18765';

async function send(url, name = '', conns = 8, kind = 'http') {
  const q = new URLSearchParams({ url, dir: '', name, conns: String(conns), kind });
  const r = await fetch(`${API}/api/add?${q.toString()}`);
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  return r.json();
}

async function notify(title, message) {
  try {
    await chrome.notifications.create({
      type: 'basic', iconUrl: 'icon128.png', title, message,
    });
  } catch (_) {}
}

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: 'qw-download', title: '使用 QW 多线程下载', contexts: ['link', 'video', 'audio', 'image'],
  });
  chrome.contextMenus.create({
    id: 'qw-video', title: '用 QW 下载视频（yt-dlp）', contexts: ['page', 'video'],
  });
});

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  const url = info.linkUrl || info.srcUrl || info.pageUrl;
  if (!url) return;
  const kind = info.menuItemId === 'qw-video' ? 'video' : 'http';
  try {
    await send(url, '', 8, kind);
    await notify('已交给 QW', kind === 'video' ? '视频任务已加入下载器' : '链接已加入下载器');
  } catch (e) {
    await notify('QW 没有响应', '请先启动 QW 多线程下载管理器，再试一次。');
  }
});

chrome.runtime.onMessage.addListener((msg, _sender, reply) => {
  if (msg?.type === 'add') {
    send(msg.url, msg.name || '', msg.conns || 8, msg.kind || 'http')
      .then((r) => reply({ ok: true, id: r.id }))
      .catch((e) => reply({ ok: false, error: String(e) }));
    return true;
  }
  if (msg?.type === 'ping') {
    fetch(`${API}/api/tasks`).then((r) => reply({ ok: r.ok })).catch(() => reply({ ok: false }));
    return true;
  }
});

// 自动接管：检测到浏览器原生下载时，取消并转给 QW。
chrome.downloads.onCreated.addListener(async (item) => {
  const cfg = await chrome.storage.local.get({ auto: false, conns: 8 });
  if (!cfg.auto) return;
  const url = item.url || item.finalUrl;
  if (!url || !/^https?:/.test(url)) return;
  if (url.includes('127.0.0.1:18765')) return;
  try {
    await send(url, item.filename ? item.filename.split(/[\\/]/).pop() : '', cfg.conns, 'http');
    await chrome.downloads.cancel(item.id);
    await chrome.downloads.erase({ id: item.id });
  } catch (_) {
    // 下载器没开就放行，不阻塞用户
  }
});
