/**
 * Self-contained ZeroBound Admin Dashboard UI (`/admin`), served directly from Cloudflare Workers
 * with zero external CDN dependencies, strict CSP, and XSS-safe DOM escaping.
 */
export function renderAdminHtml(cspNonce: string): string {
  return `<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>ZeroBound 用户与设备管理后台</title>
  <style>
    :root {
      --bg: #f4f7fb;
      --card: #ffffff;
      --border: #e2e8f0;
      --text: #0f172a;
      --muted: #64748b;
      --primary: #1677ff;
      --primary-hover: #0958d9;
      --green: #16a34a;
      --green-bg: #dcfce7;
      --gray-bg: #f1f5f9;
      --red: #dc2626;
      --red-bg: #fee2e2;
      --amber: #d97706;
      --amber-bg: #fef3c7;
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", "PingFang SC", "Microsoft YaHei", Roboto, sans-serif;
      background: var(--bg);
      color: var(--text);
      font-size: 14px;
      line-height: 1.5;
    }
    .login-wrap {
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 20px;
    }
    .login-card {
      width: 100%;
      max-width: 390px;
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: 16px;
      padding: 30px 28px;
      box-shadow: 0 12px 32px rgba(15, 23, 42, 0.08);
    }
    .login-title {
      font-size: 20px;
      font-weight: 700;
      margin: 0 0 6px;
    }
    .login-sub {
      color: var(--muted);
      font-size: 13px;
      margin: 0 0 22px;
    }
    .field {
      width: 100%;
      padding: 11px 13px;
      border: 1px solid #cbd5e1;
      border-radius: 10px;
      font-size: 14px;
      outline: none;
      transition: border-color .15s;
    }
    .field:focus { border-color: var(--primary); }
    .btn {
      display: inline-flex;
      align-items: center;
      justify-content: center;
      gap: 6px;
      padding: 10px 16px;
      border-radius: 10px;
      border: 1px solid transparent;
      font-size: 13.5px;
      font-weight: 600;
      cursor: pointer;
      transition: background .15s, opacity .15s;
    }
    .btn:disabled { opacity: 0.55; cursor: not-allowed; }
    .btn-primary { background: var(--primary); color: #fff; }
    .btn-primary:hover:not(:disabled) { background: var(--primary-hover); }
    .btn-outline { background: #fff; color: #334155; border-color: var(--border); }
    .btn-outline:hover:not(:disabled) { background: #f8fafc; }
    .btn-danger { background: #fff; color: var(--red); border-color: #fecaca; padding: 5px 10px; font-size: 12px; }
    .btn-danger:hover:not(:disabled) { background: var(--red-bg); }
    .err-msg {
      margin-top: 12px;
      padding: 9px 12px;
      border-radius: 8px;
      background: var(--red-bg);
      color: var(--red);
      font-size: 12.5px;
    }
    .hidden { display: none !important; }

    /* Main Dashboard */
    .topbar {
      position: sticky;
      top: 0;
      z-index: 20;
      background: rgba(255,255,255,0.95);
      backdrop-filter: blur(8px);
      border-bottom: 1px solid var(--border);
      padding: 14px 24px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 16px;
      flex-wrap: wrap;
    }
    .brand {
      display: flex;
      align-items: center;
      gap: 10px;
      font-weight: 700;
      font-size: 16px;
    }
    .brand-dot {
      width: 10px;
      height: 10px;
      border-radius: 50%;
      background: var(--primary);
      box-shadow: 0 0 0 4px rgba(22, 119, 255, 0.16);
    }
    .topbar-right {
      display: flex;
      align-items: center;
      gap: 10px;
      flex-wrap: wrap;
    }
    .meta-time { color: var(--muted); font-size: 12.5px; }
    .container {
      max-width: 1360px;
      margin: 0 auto;
      padding: 22px 24px 48px;
    }
    .kpi-grid {
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
      gap: 14px;
      margin-bottom: 20px;
    }
    .kpi-card {
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: 14px;
      padding: 18px 20px;
    }
    .kpi-label { color: var(--muted); font-size: 12.5px; font-weight: 600; }
    .kpi-value { font-size: 28px; font-weight: 700; margin: 6px 0 4px; letter-spacing: -0.5px; }
    .kpi-sub { font-size: 12px; color: var(--muted); }

    .panel {
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: 14px;
      overflow: hidden;
    }
    .panel-head {
      padding: 14px 18px;
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 12px;
      flex-wrap: wrap;
    }
    .tabs { display: flex; gap: 6px; flex-wrap: wrap; }
    .tab {
      padding: 7px 14px;
      border-radius: 9px;
      border: 1px solid transparent;
      background: transparent;
      color: var(--muted);
      font-weight: 600;
      font-size: 13.5px;
      cursor: pointer;
    }
    .tab.active {
      background: #eff6ff;
      color: var(--primary);
      border-color: #bfdbfe;
    }
    .controls { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
    .search-input {
      width: 240px;
      padding: 7px 12px;
      border: 1px solid #cbd5e1;
      border-radius: 9px;
      font-size: 13px;
      outline: none;
    }
    .search-input:focus { border-color: var(--primary); }
    .select-filter {
      padding: 7px 10px;
      border: 1px solid #cbd5e1;
      border-radius: 9px;
      background: #fff;
      font-size: 13px;
      color: var(--text);
    }
    .table-wrap { overflow-x: auto; }
    table {
      width: 100%;
      border-collapse: collapse;
      font-size: 13px;
    }
    th {
      text-align: left;
      padding: 11px 14px;
      background: #f8fafc;
      color: #475569;
      font-weight: 600;
      font-size: 12px;
      border-bottom: 1px solid var(--border);
      white-space: nowrap;
    }
    td {
      padding: 12px 14px;
      border-bottom: 1px solid #f1f5f9;
      vertical-align: top;
    }
    tr:hover td { background: #fafcff; }
    .badge {
      display: inline-flex;
      align-items: center;
      gap: 5px;
      padding: 2px 9px;
      border-radius: 999px;
      font-size: 11.5px;
      font-weight: 600;
      white-space: nowrap;
    }
    .badge-online { background: var(--green-bg); color: #15803d; }
    .badge-offline { background: var(--gray-bg); color: #64748b; }
    .badge-os { background: #eff6ff; color: #1d4ed8; }
    .badge-nat { background: var(--amber-bg); color: #b45309; }
    .dot { width: 6px; height: 6px; border-radius: 50%; display: inline-block; }
    .dot-green { background: var(--green); }
    .dot-gray { background: #94a3b8; }
    .mono { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 12.5px; }
    .sub-text { color: var(--muted); font-size: 12px; margin-top: 2px; }
    .dev-list {
      display: flex;
      flex-direction: column;
      gap: 6px;
      margin-top: 4px;
    }
    .dev-chip {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      padding: 6px 9px;
      background: #f8fafc;
      border: 1px solid #e2e8f0;
      border-radius: 8px;
      font-size: 12px;
    }
    .stats-grid {
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(320px, 1fr));
      gap: 16px;
      padding: 18px;
    }
    .stat-box {
      border: 1px solid var(--border);
      border-radius: 12px;
      padding: 16px;
      background: #fff;
    }
    .stat-box h3 { margin: 0 0 12px; font-size: 14px; }
    .bar-row { margin-bottom: 10px; }
    .bar-head { display: flex; justify-content: space-between; font-size: 12.5px; margin-bottom: 4px; }
    .bar-track { height: 8px; background: #f1f5f9; border-radius: 99px; overflow: hidden; }
    .bar-fill { height: 100%; background: var(--primary); border-radius: 99px; }
    .empty { text-align: center; color: var(--muted); padding: 40px 16px; }
    label.toggle {
      display: inline-flex;
      align-items: center;
      gap: 6px;
      font-size: 12.5px;
      color: #475569;
      cursor: pointer;
    }
  </style>
</head>
<body>
  <div id="loginView" class="login-wrap">
    <form id="loginForm" class="login-card">
      <h1 class="login-title">ZeroBound 管理后台</h1>
      <p class="login-sub">查看全量注册用户、绑定设备、在线状态与地区分布</p>
      <input id="adminPw" class="field" type="password" placeholder="请输入管理员密码" autocomplete="current-password" required />
      <button id="loginBtn" type="submit" class="btn btn-primary" style="width:100%;margin-top:14px;">登录后台</button>
      <div id="loginErr" class="err-msg hidden"></div>
    </form>
  </div>

  <div id="appView" class="hidden">
    <header class="topbar">
      <div class="brand">
        <span class="brand-dot"></span>
        <span>ZeroBound 用户与设备管理后台</span>
      </div>
      <div class="topbar-right">
        <span id="lastUpdated" class="meta-time">正在加载...</span>
        <label class="toggle">
          <input id="autoRefreshChk" type="checkbox" checked />
          15秒自动刷新
        </label>
        <button id="refreshBtn" class="btn btn-outline" type="button">刷新数据</button>
        <button id="logoutBtn" class="btn btn-outline" type="button">退出登录</button>
      </div>
    </header>

    <main class="container">
      <section class="kpi-grid" id="kpiGrid"></section>

      <section class="panel">
        <div class="panel-head">
          <div class="tabs">
            <button class="tab active" data-tab="users" type="button">注册用户</button>
            <button class="tab" data-tab="devices" type="button">全部设备</button>
            <button class="tab" data-tab="regions" type="button">地区与系统分布</button>
          </div>
          <div class="controls">
            <input id="searchInput" class="search-input" type="search" placeholder="搜索账号、设备名、设备码、地区..." />
            <select id="statusFilter" class="select-filter">
              <option value="all">全部状态</option>
              <option value="online">仅看在线</option>
              <option value="offline">仅看离线</option>
            </select>
          </div>
        </div>

        <div id="tabUsers" class="table-wrap"></div>
        <div id="tabDevices" class="table-wrap hidden"></div>
        <div id="tabRegions" class="hidden"></div>
      </section>
    </main>
  </div>

  <script nonce="${cspNonce}">
    (function () {
      let state = { data: null, tab: 'users', query: '', filter: 'all', timer: null };

      const loginView = document.getElementById('loginView');
      const appView = document.getElementById('appView');
      const loginForm = document.getElementById('loginForm');
      const adminPw = document.getElementById('adminPw');
      const loginBtn = document.getElementById('loginBtn');
      const loginErr = document.getElementById('loginErr');
      const lastUpdated = document.getElementById('lastUpdated');
      const kpiGrid = document.getElementById('kpiGrid');
      const tabUsers = document.getElementById('tabUsers');
      const tabDevices = document.getElementById('tabDevices');
      const tabRegions = document.getElementById('tabRegions');
      const searchInput = document.getElementById('searchInput');
      const statusFilter = document.getElementById('statusFilter');
      const autoRefreshChk = document.getElementById('autoRefreshChk');

      function esc(v) {
        return String(v == null ? '' : v)
          .replace(/&/g, '&amp;')
          .replace(/</g, '&lt;')
          .replace(/>/g, '&gt;')
          .replace(/"/g, '&quot;')
          .replace(/'/g, '&#39;');
      }

      function fmtTime(ms) {
        if (!ms || ms <= 0) return '-';
        const d = new Date(ms);
        const pad = (n) => String(n).padStart(2, '0');
        return d.getFullYear() + '-' + pad(d.getMonth() + 1) + '-' + pad(d.getDate()) +
          ' ' + pad(d.getHours()) + ':' + pad(d.getMinutes()) + ':' + pad(d.getSeconds());
      }

      function fmtCode9(code) {
        const s = String(code || '').padStart(9, '0');
        if (s.length !== 9 || s === '000000000') return '-';
        return s.slice(0, 3) + ' ' + s.slice(3, 6) + ' ' + s.slice(6, 9);
      }

      function fmtGeo(country, region, city) {
        const parts = [country, region, city].filter(Boolean);
        return parts.length ? parts.join(' · ') : '待上报（下次登录/连线自动采集）';
      }

      function fmtNat(nat) {
        const m = {
          open: '公网直连',
          open_internet: '公网直连',
          full_cone: '全锥形 NAT1',
          restricted_cone: '受限锥形 NAT2',
          port_restricted_cone: '端口受限 NAT3',
          cone: '锥形 NAT',
          symmetric_linear: '对称 NAT4(线性)',
          symmetric_random: '对称 NAT4(随机)',
          symmetric: '对称 NAT4',
        };
        return m[String(nat || '').toLowerCase()] || (nat && nat !== 'unknown' ? nat : '未知');
      }

      function showLogin(errText) {
        appView.classList.add('hidden');
        loginView.classList.remove('hidden');
        if (state.timer) { clearInterval(state.timer); state.timer = null; }
        if (errText) {
          loginErr.textContent = errText;
          loginErr.classList.remove('hidden');
        } else {
          loginErr.classList.add('hidden');
        }
      }

      function showApp() {
        loginView.classList.add('hidden');
        appView.classList.remove('hidden');
        setupAutoRefresh();
      }

      function setupAutoRefresh() {
        if (state.timer) { clearInterval(state.timer); state.timer = null; }
        if (autoRefreshChk.checked) {
          state.timer = setInterval(() => loadOverview(true), 15000);
        }
      }

      async function loadOverview(silent) {
        try {
          const resp = await fetch('/api/admin/overview', { credentials: 'same-origin' });
          if (resp.status === 401) {
            showLogin(silent ? '登录会话已过期，请重新登录' : '');
            return;
          }
          const json = await resp.json();
          if (!resp.ok || !json.ok) {
            showLogin(json.message || json.error || '加载后台数据失败');
            return;
          }
          state.data = json;
          showApp();
          lastUpdated.textContent = '更新于 ' + fmtTime(json.serverUnixMs || Date.now());
          renderAll();
        } catch (err) {
          if (!silent) showLogin('网络请求失败：' + err.message);
        }
      }

      function renderKpis(s) {
        const topGeo = (state.data.geoStats && state.data.geoStats[0])
          ? fmtGeo(state.data.geoStats[0].country, state.data.geoStats[0].region, state.data.geoStats[0].city)
          : '暂无地区数据';
        kpiGrid.innerHTML = [
          {
            label: '注册用户总数',
            value: s.totalUsers,
            sub: '24小时新增 +' + s.newUsers24h + ' · 近7天 +' + s.newUsers7d,
          },
          {
            label: '当前在线用户',
            value: s.onlineUsers,
            sub: '活跃率 ' + (s.totalUsers > 0 ? Math.round((s.onlineUsers / s.totalUsers) * 100) : 0) + '%',
          },
          {
            label: '总设备数 / 在线设备',
            value: s.totalDevices + ' / ' + s.onlineDevices,
            sub: '含未登录在线访客设备 ' + s.guestOnlineDevices + ' 台',
          },
          {
            label: '主要活跃地区',
            value: (state.data.geoStats || []).length + ' 个地区',
            sub: 'Top 1：' + topGeo,
          },
        ].map((c) =>
          '<div class="kpi-card">' +
            '<div class="kpi-label">' + esc(c.label) + '</div>' +
            '<div class="kpi-value">' + esc(c.value) + '</div>' +
            '<div class="kpi-sub">' + esc(c.sub) + '</div>' +
          '</div>'
        ).join('');
      }

      function matchesStatus(online) {
        if (state.filter === 'online') return Boolean(online);
        if (state.filter === 'offline') return !online;
        return true;
      }

      function renderUsers() {
        const q = state.query.trim().toLowerCase();
        const users = (state.data.users || []).filter((u) => {
          if (!matchesStatus(u.online)) return false;
          if (!q) return true;
          const hay = [
            u.username, u.accountId, u.country, u.region, u.city, u.isp,
            ...(u.devices || []).map((d) => [d.hostname, d.deviceCode9, d.osTag, d.country, d.region, d.city].join(' '))
          ].join(' ').toLowerCase();
          return hay.includes(q);
        });

        if (!users.length) {
          tabUsers.innerHTML = '<div class="empty">暂无匹配的用户记录</div>';
          return;
        }

        const rows = users.map((u) => {
          const devHtml = (u.devices && u.devices.length)
            ? '<div class="dev-list">' + u.devices.map((d) =>
                '<div class="dev-chip">' +
                  '<div>' +
                    '<span class="dot ' + (d.online ? 'dot-green' : 'dot-gray') + '"></span> ' +
                    '<strong>' + esc(d.hostname) + '</strong> ' +
                    '<span class="badge badge-os">' + esc(d.osTag) + '</span> ' +
                    '<span class="mono">' + esc(fmtCode9(d.deviceCode9)) + '</span>' +
                    '<div class="sub-text">' + esc(fmtGeo(d.country, d.region, d.city)) +
                      (d.isp ? ' · ' + esc(d.isp) : '') +
                      (d.natType && d.natType !== 'unknown' ? ' · ' + esc(fmtNat(d.natType)) : '') +
                    '</div>' +
                  '</div>' +
                  '<button class="btn btn-danger" data-del-dev="' + esc(d.deviceId) + '" type="button">解绑</button>' +
                '</div>'
              ).join('') + '</div>'
            : '<span class="sub-text">暂未绑定设备</span>';

          return '<tr>' +
            '<td>' +
              '<div><strong>' + esc(u.username) + '</strong></div>' +
              '<div class="sub-text mono">' + esc(u.accountId) + '</div>' +
            '</td>' +
            '<td>' +
              '<span class="badge ' + (u.online ? 'badge-online' : 'badge-offline') + '">' +
                '<span class="dot ' + (u.online ? 'dot-green' : 'dot-gray') + '"></span>' +
                (u.online ? '在线' : '离线') +
              '</span>' +
              '<div class="sub-text">设备 ' + esc(u.onlineDeviceCount) + '/' + esc(u.deviceCount) + ' 在线</div>' +
            '</td>' +
            '<td>' +
              '<div>' + esc(fmtGeo(u.country, u.region, u.city)) + '</div>' +
              (u.isp ? '<div class="sub-text">' + esc(u.isp) + '</div>' : '') +
            '</td>' +
            '<td style="min-width:300px;">' + devHtml + '</td>' +
            '<td>' +
              '<div>注册：' + esc(fmtTime(u.createdAtMs)) + '</div>' +
              '<div class="sub-text">活跃：' + esc(fmtTime(u.lastActiveMs || u.lastLoginMs || u.createdAtMs)) + '</div>' +
            '</td>' +
            '<td>' +
              '<button class="btn btn-danger" data-del-user="' + esc(u.accountId) + '" data-del-name="' + esc(u.username) + '" type="button">删除用户</button>' +
            '</td>' +
          '</tr>';
        }).join('');

        tabUsers.innerHTML =
          '<table><thead><tr>' +
            '<th>用户（邮箱/账号）</th><th>在线状态</th><th>地区 / 运营商</th><th>名下设备</th><th>注册与活跃时间</th><th>操作</th>' +
          '</tr></thead><tbody>' + rows + '</tbody></table>';
      }

      function renderDevices() {
        const q = state.query.trim().toLowerCase();
        const devices = (state.data.devices || []).filter((d) => {
          if (!matchesStatus(d.online)) return false;
          if (!q) return true;
          const hay = [
            d.hostname, d.deviceId, d.deviceCode9, d.osTag, d.accountUsername,
            d.country, d.region, d.city, d.isp, d.natType
          ].join(' ').toLowerCase();
          return hay.includes(q);
        });

        if (!devices.length) {
          tabDevices.innerHTML = '<div class="empty">暂无匹配的设备记录</div>';
          return;
        }

        const rows = devices.map((d) =>
          '<tr>' +
            '<td>' +
              '<div><strong>' + esc(d.hostname) + '</strong></div>' +
              '<div class="sub-text mono">' + esc(d.deviceId) + '</div>' +
            '</td>' +
            '<td class="mono">' + esc(fmtCode9(d.deviceCode9)) + '</td>' +
            '<td><span class="badge badge-os">' + esc(d.osTag) + '</span></td>' +
            '<td>' +
              '<span class="badge ' + (d.online ? 'badge-online' : 'badge-offline') + '">' +
                '<span class="dot ' + (d.online ? 'dot-green' : 'dot-gray') + '"></span>' +
                (d.online ? '在线' : '离线') +
              '</span>' +
            '</td>' +
            '<td>' + (d.accountUsername ? '<strong>' + esc(d.accountUsername) + '</strong>' : '<span class="sub-text">未登录访客</span>') + '</td>' +
            '<td><span class="badge badge-nat">' + esc(fmtNat(d.natType)) + '</span></td>' +
            '<td>' +
              '<div>' + esc(fmtGeo(d.country, d.region, d.city)) + '</div>' +
              (d.isp ? '<div class="sub-text">' + esc(d.isp) + '</div>' : '') +
            '</td>' +
            '<td>' + esc(fmtTime(d.lastSeenMs)) + '</td>' +
            '<td><button class="btn btn-danger" data-del-dev="' + esc(d.deviceId) + '" type="button">移除</button></td>' +
          '</tr>'
        ).join('');

        tabDevices.innerHTML =
          '<table><thead><tr>' +
            '<th>设备名</th><th>9 位设备码</th><th>系统</th><th>状态</th><th>所属用户</th><th>NAT 类型</th><th>地区 / 运营商</th><th>最近心跳</th><th>操作</th>' +
          '</tr></thead><tbody>' + rows + '</tbody></table>';
      }

      function renderBarList(title, items) {
        if (!items.length) {
          return '<div class="stat-box"><h3>' + esc(title) + '</h3><div class="sub-text">暂无统计数据</div></div>';
        }
        const maxVal = Math.max(1, ...items.map((x) => x.count));
        return '<div class="stat-box"><h3>' + esc(title) + '</h3>' +
          items.map((it) => {
            const pct = Math.max(4, Math.round((it.count / maxVal) * 100));
            return '<div class="bar-row">' +
              '<div class="bar-head"><span>' + esc(it.label) + '</span><span><strong>' + esc(it.count) + '</strong>' + (it.sub ? ' <span class="sub-text">' + esc(it.sub) + '</span>' : '') + '</span></div>' +
              '<div class="bar-track"><div class="bar-fill" style="width:' + pct + '%"></div></div>' +
            '</div>';
          }).join('') + '</div>';
      }

      function renderRegions() {
        const geoItems = (state.data.geoStats || []).slice(0, 20).map((g) => ({
          label: fmtGeo(g.country, g.region, g.city),
          count: g.deviceCount,
          sub: '用户 ' + g.userCount + ' · 在线设备 ' + g.onlineDeviceCount,
        }));
        const osItems = Object.entries(state.data.osStats || {})
          .map(([k, v]) => ({ label: k, count: v }))
          .sort((a, b) => b.count - a.count);
        const natItems = Object.entries(state.data.natStats || {})
          .map(([k, v]) => ({ label: fmtNat(k), count: v }))
          .sort((a, b) => b.count - a.count);

        tabRegions.innerHTML = '<div class="stats-grid">' +
          renderBarList('地区分布（国家 / 省 / 市）', geoItems) +
          renderBarList('操作系统分布', osItems) +
          renderBarList('NAT 网络类型分布', natItems) +
        '</div>';
      }

      function renderAll() {
        if (!state.data) return;
        renderKpis(state.data.summary);
        renderUsers();
        renderDevices();
        renderRegions();
        tabUsers.classList.toggle('hidden', state.tab !== 'users');
        tabDevices.classList.toggle('hidden', state.tab !== 'devices');
        tabRegions.classList.toggle('hidden', state.tab !== 'regions');
      }

      loginForm.addEventListener('submit', async (ev) => {
        ev.preventDefault();
        loginBtn.disabled = true;
        loginErr.classList.add('hidden');
        try {
          const resp = await fetch('/api/admin/login', {
            method: 'POST',
            credentials: 'same-origin',
            headers: { 'content-type': 'application/json' },
            body: JSON.stringify({ password: adminPw.value }),
          });
          const json = await resp.json();
          if (!resp.ok || !json.ok) {
            loginErr.textContent = json.message || json.error || '登录失败';
            loginErr.classList.remove('hidden');
          } else {
            adminPw.value = '';
            await loadOverview(false);
          }
        } catch (err) {
          loginErr.textContent = '请求失败：' + err.message;
          loginErr.classList.remove('hidden');
        } finally {
          loginBtn.disabled = false;
        }
      });

      document.getElementById('refreshBtn').addEventListener('click', () => loadOverview(false));
      document.getElementById('logoutBtn').addEventListener('click', async () => {
        await fetch('/api/admin/logout', {
          method: 'POST',
          credentials: 'same-origin',
          headers: { 'x-zb-admin-csrf': '1' },
        });
        state.data = null;
        showLogin('');
      });
      autoRefreshChk.addEventListener('change', setupAutoRefresh);
      searchInput.addEventListener('input', () => { state.query = searchInput.value; renderAll(); });
      statusFilter.addEventListener('change', () => { state.filter = statusFilter.value; renderAll(); });

      document.querySelectorAll('.tab').forEach((btn) => {
        btn.addEventListener('click', () => {
          document.querySelectorAll('.tab').forEach((b) => b.classList.remove('active'));
          btn.classList.add('active');
          state.tab = btn.getAttribute('data-tab') || 'users';
          renderAll();
        });
      });

      document.addEventListener('click', async (ev) => {
        const t = ev.target;
        if (!(t instanceof HTMLElement)) return;
        const delUser = t.getAttribute('data-del-user');
        if (delUser) {
          const name = t.getAttribute('data-del-name') || delUser;
          if (!confirm('确认永久删除用户「' + name + '」及其绑定的设备记录？')) return;
          const resp = await fetch('/api/admin/users?accountId=' + encodeURIComponent(delUser), {
            method: 'DELETE',
            credentials: 'same-origin',
            headers: { 'x-zb-admin-csrf': '1' },
          });
          if (resp.ok) await loadOverview(false);
          return;
        }
        const delDev = t.getAttribute('data-del-dev');
        if (delDev) {
          if (!confirm('确认解绑并移除设备 ' + delDev + '？')) return;
          const resp = await fetch('/api/admin/devices?deviceId=' + encodeURIComponent(delDev), {
            method: 'DELETE',
            credentials: 'same-origin',
            headers: { 'x-zb-admin-csrf': '1' },
          });
          if (resp.ok) await loadOverview(false);
        }
      });

      loadOverview(true);
    })();
  </script>
</body>
</html>`;
}
