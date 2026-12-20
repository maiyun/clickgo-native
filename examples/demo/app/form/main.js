import * as clickgo from 'clickgo';

export default class extends clickgo.form.AbstractForm {

    activeRole = 'admin';

    daemonState = {
        'mode': 'checking',
        'ticks': 0,
        'syncEnabled': true,
        'error': '',
    };

    watchId = '';

    tempDir = '/tmp';

    counter = 0;

    logText = '';

    get currentLang() {
        return this.locale === 'sc' ? 'sc' : 'en';
    }

    get roleLabel() {
        return this.activeRole === 'admin'
            ? this.l('role.adminLabel')
            : this.l('role.pluginLabel');
    }

    get daemonText() {
        const s = this.daemonState;
        if (s.mode === 'running') {
            return this.l(s.syncEnabled ? 'daemon.running' : 'daemon.paused', [String(s.ticks)]);
        }
        if (s.mode === 'shell') {
            return this.l('daemon.shell');
        }
        if (s.mode === 'error') {
            return this.l('daemon.error', [s.error || this.l('daemon.unknownError')]);
        }
        return this.l('daemon.checking');
    }

    get extNote() {
        return this.daemonState.mode === 'shell'
            ? this.l('sec2.descShell')
            : this.l('sec2.descDaemon');
    }

    get activeTarget() {
        return this.activeRole === 'admin' ? this : 'task-plugin';
    }

    async onMounted() {
        // --- 按浏览器语言自动匹配：简体中文显示 sc，其余统一回退 en ---
        const detected = clickgo.tool.lang.getCodeByAccept() === 'sc' ? 'sc' : 'en';
        this.applyLang(detected, false);

        if (!clickgo.isNative()) {
            this.appendLog('ERR', this.l('log.notNative'));
            return;
        }

        const adminSession = clickgo.native.getSession(this);
        if (!adminSession) {
            this.appendLog('ERR', this.l('log.noSession'));
            return;
        }

        try {
            const info = await clickgo.native.getHostInfo(this);
            if (info && info.tempDir) {
                this.tempDir = String(info.tempDir).replace(/[\\/]+$/, '');
            }
        }
        catch {}

        // --- 用当前主会话派生一个受限插件子会话，用于双身份权限对比测试 ---
        const pluginSession = await clickgo.native.registerChildSession(this, 'task-plugin', 'net.maiyun.demo.plugin', [
            'window.state',
            'storage.app',
            'db.app',
            'system.dialog',
            'system.notify',
            'ext.demo.write',
            {
                'allow': 'ext.demo.bucket',
                'scope': { 'resources': ['tenant-a/shared-*'] },
            },
        ]);

        this.appendLog('INFO', this.l('log.ready'), {
            'locale': this.currentLang,
            'platform': clickgo.getPlatform(),
            'frame': clickgo.hasFrame(),
            'admin': adminSession,
            'plugin': pluginSession ? {
                'taskId': pluginSession.taskId,
                'appId': pluginSession.appId,
                'granted': pluginSession.granted,
                'pending': pluginSession.pending,
            } : null,
        });

        // --- 注册标准 ClickGo Shared Command，验证 .cga 内置命令系统 ---
        clickgo.command.register(this, {
            'name': 'counter.add',
            'title': 'Increase counter',
            'description': 'Increase demo counter inside the loaded .cga form.',
            'inputSchema': {
                'type': 'object',
                'properties': { 'amount': { 'type': 'integer', 'minimum': 1, 'maximum': 10 } },
                'required': ['amount'],
                'additionalProperties': false,
            },
            'exposed': true,
            'execute': (args) => {
                this.counter += args['amount'];
                return clickgo.command.success({ 'counter': this.counter });
            },
        });

        // --- 订阅宿主实时事件（绑定 formId，窗体关闭时自动解绑） ---
        clickgo.native.on(this, 'ext.demo.tick', (ev) => this.renderDaemon(ev), false, this.formId);
        clickgo.native.on(this, 'tray.menu', (ev) => this.appendLog('INFO', this.l('log.trayMenu'), ev), false, this.formId);
        clickgo.native.on(this, 'tray.click', (ev) => this.appendLog('INFO', this.l('log.trayClick'), ev), false, this.formId);
        clickgo.native.on(this, 'system.openFiles', (ev) => this.appendLog('INFO', this.l('log.openFiles'), ev), false, this.formId);
        clickgo.native.on(this, 'fs.watch.event', (ev) => this.appendLog('INFO', this.l('log.fsWatch'), ev), false, this.formId);
        clickgo.native.on(this, 'net.tcp.event', (ev) => this.appendLog('INFO', this.l('log.tcpEvent'), ev), false, this.formId);

        clickgo.native.ext.invoke(this, 'ext.demo.daemonStatus')
            .then((ev) => this.renderDaemon(ev))
            .catch((err) => {
                if (err && err.code === 'NOT_FOUND') {
                    this.daemonState = {
                        'mode': 'shell',
                        'ticks': 0,
                        'syncEnabled': false,
                        'error': '',
                    };
                    return;
                }
                this.daemonState = {
                    'mode': 'error',
                    'ticks': 0,
                    'syncEnabled': false,
                    'error': err?.message || '',
                };
            });
    }

    applyLang(lang, log = true) {
        const target = lang === 'sc' ? 'sc' : 'en';
        clickgo.task.setLocaleLang(this, target);
        clickgo.core.config.locale = target;
        if (log) {
            this.appendLog('INFO', this.l('log.switchedLang', [target]));
        }
    }

    toggleLang() {
        this.applyLang(this.currentLang === 'sc' ? 'en' : 'sc', true);
    }

    renderDaemon(ev) {
        this.daemonState = {
            'mode': 'running',
            'ticks': ev.ticks,
            'syncEnabled': Boolean(ev.syncEnabled),
            'error': '',
        };
    }

    appendLog(level, title, detail) {
        const time = new Date().toLocaleTimeString();
        const body = detail === undefined
            ? `[${time}] [${level}] ${title}`
            : `[${time}] [${level}] ${title}\n${typeof detail === 'string' ? detail : JSON.stringify(detail, null, 2)}`;
        this.logText = this.logText ? `${this.logText}\n${body}` : body;
    }

    clearLog() {
        this.logText = '';
    }

    switchRole(role) {
        this.activeRole = role;
        this.appendLog('INFO', this.l('log.switchedRole', [this.roleLabel]));
    }

    async runAction(label, fn) {
        try {
            const res = await fn();
            this.appendLog('OK', `[${this.activeRole}] ${label}`, res);
        }
        catch (err) {
            this.appendLog('ERR', `[${this.activeRole}] ${label} (${err.code || 'ERROR'})`, err.message);
        }
    }

    onHostInfo() {
        return this.runAction('host.info', () => clickgo.native.getHostInfo(this.activeTarget));
    }

    joinTemp(name) {
        const sep = clickgo.getPlatform() === 'win32' ? '\\' : '/';
        return `${this.tempDir}${sep}${name}`;
    }

    onCheckTempOk() {
        const targetPath = this.joinTemp('clickgo-demo.txt');
        return this.runAction(`check fs.read ${targetPath}`, () => clickgo.native.checkPermission(this.activeTarget, {
            'action': 'fs.read',
            'path': targetPath,
        }));
    }

    onCheckPasswdDeny() {
        const deniedPath = clickgo.getPlatform() === 'win32'
            ? 'C:\\Windows\\System32\\drivers\\etc\\hosts'
            : '/etc/passwd';
        return this.runAction(`check fs.read ${deniedPath}`, () => clickgo.native.checkPermission(this.activeTarget, {
            'action': 'fs.read',
            'path': deniedPath,
        }));
    }

    onRequestExtControl() {
        return this.runAction(this.l('log.actionRequestControl'), () => clickgo.native.requestPermission(
            this.activeTarget,
            ['ext.demo.control'],
            this.l('sec1.requestReason'),
        ));
    }

    onExtStatus() {
        return this.runAction('ext.demo.daemonStatus', () => clickgo.native.ext.invoke(this.activeTarget, 'ext.demo.daemonStatus'));
    }

    onExtToggle() {
        return this.runAction('ext.demo.toggleSync', () => clickgo.native.ext.invoke(this.activeTarget, 'ext.demo.toggleSync'));
    }

    onExtBucketOk() {
        return this.runAction('ext.demo.bindBucket (tenant-a/shared-docs)', () => clickgo.native.ext.invoke(this.activeTarget, 'ext.demo.bindBucket', {
            'tenantId': 'tenant-a',
            'bucket': 'shared-docs',
        }));
    }

    onExtBucketDeny() {
        return this.runAction('ext.demo.bindBucket (tenant-b/private)', () => clickgo.native.ext.invoke(this.activeTarget, 'ext.demo.bindBucket', {
            'tenantId': 'tenant-b',
            'bucket': 'private',
        }));
    }

    onTrayUpdate() {
        const now = new Date().toLocaleTimeString();
        return this.runAction('tray.update', () => clickgo.native.tray.update(this.activeTarget, {
            'tooltip': this.l('sec3.trayTooltip', [this.activeRole, now]),
            'menu': [
                { 'id': '__cg_show__', 'label': this.l('sec3.trayOpen') },
                { 'id': 'custom-sync-now', 'label': this.l('sec3.traySync', [now]) },
                { 'id': 'sep', 'separator': true },
                { 'id': '__cg_quit__', 'label': this.l('sec3.trayQuit') },
            ],
        }));
    }

    onWindowClose() {
        return this.runAction(this.l('log.actionWindowClose'), () => clickgo.native.close(this));
    }

    onNotify() {
        return this.runAction('system.notify', () => clickgo.native.notify(
            this.activeTarget,
            this.l('appTitle'),
            this.l('sec3.notifyBody', [this.activeRole]),
        ));
    }

    onDialog() {
        return this.runAction('system.dialog.message', async () => {
            const buttonIndex = await clickgo.native.dialog({
                'type': 'info',
                'title': this.l('appTitle'),
                'message': this.l('sec3.dialogMsg'),
                'detail': this.l('sec3.dialogDetail', [this.roleLabel]),
                'buttons': [this.l('sec3.dialogOk'), this.l('sec3.dialogCancel')],
            }, this.activeTarget);
            return { 'buttonIndex': buttonIndex };
        });
    }

    onClipboard() {
        return this.runAction('system.clipboard', async () => {
            const sample = `ClickGo Native v4 (${this.activeRole}) @ ${new Date().toISOString()}`;
            await clickgo.native.clipboard.writeText(this.activeTarget, sample);
            const readBack = await clickgo.native.clipboard.readText(this.activeTarget);
            return { 'written': sample, 'readBack': readBack };
        });
    }

    onCheckUpdate() {
        return this.runAction('update.check', () => clickgo.native.invoke(this.activeTarget, 'update.check'));
    }

    onQuit() {
        return this.runAction('host.quit', () => clickgo.native.quit(this.activeTarget));
    }

    onFsDemo() {
        return this.runAction(this.l('log.actionFsDemo'), async () => {
            const path = this.joinTemp('clickgo-v4-cga.txt');
            await clickgo.native.fs.writeText(this.activeTarget, path, `ClickGo .cga @ ${new Date().toISOString()}\n`);
            const content = await clickgo.native.fs.readText(this.activeTarget, path);
            const hash = await clickgo.native.fs.hash(this.activeTarget, path, 'blake3');
            return { 'path': path, 'content': content.trim(), 'blake3': hash };
        });
    }

    onFsWatch() {
        return this.runAction(this.watchId ? this.l('log.actionWatchStop') : this.l('log.actionWatchStart'), async () => {
            if (this.watchId) {
                const ok = await clickgo.native.fs.unwatch(this.activeTarget, this.watchId);
                const old = this.watchId;
                this.watchId = '';
                return { 'unwatched': old, 'ok': ok };
            }
            const res = await clickgo.native.fs.watch(this.activeTarget, {
                'path': this.tempDir,
                'recursive': false,
                'debounceMs': 150,
                'ignore': ['**/*.tmp'],
            });
            this.watchId = res.handleId;
            return res;
        });
    }

    onPickAndRead() {
        return this.runAction(this.l('log.actionPickAndRead'), async () => {
            const paths = await clickgo.native.open({ 'title': this.l('sec4.pickTitle') }, this.activeTarget);
            if (!paths || paths.length === 0) {
                return { 'cancelled': true };
            }
            const content = await clickgo.native.fs.readText(this.activeTarget, paths[0]);
            return { 'path': paths[0], 'preview': content.slice(0, 240) };
        });
    }

    onDbDemo() {
        return this.runAction(this.l('log.actionDbDemo'), async () => {
            const { handleId } = await clickgo.native.db.openApp(this.activeTarget, 'notes');
            await clickgo.native.db.execute(
                this.activeTarget,
                handleId,
                'CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, author TEXT, created_at TEXT)',
            );
            await clickgo.native.db.execute(
                this.activeTarget,
                handleId,
                'INSERT INTO notes (author, created_at) VALUES (?1, ?2)',
                [this.activeRole, new Date().toISOString()],
            );
            const rows = await clickgo.native.db.query(this.activeTarget, handleId, 'SELECT * FROM notes ORDER BY id DESC LIMIT 5');
            await clickgo.native.db.close(this.activeTarget, handleId);
            return rows;
        });
    }

    onStorageDemo() {
        return this.runAction(this.l('log.actionStorageDemo'), async () => {
            const prev = await clickgo.native.invoke(this.activeTarget, 'storage.get', { 'key': 'visitCount' });
            const next = ((prev.exists && typeof prev.value === 'number') ? prev.value : 0) + 1;
            await clickgo.native.invoke(this.activeTarget, 'storage.set', { 'key': 'visitCount', 'value': next });
            return { 'app': this.activeRole, 'visitCount': next };
        });
    }

    onTcpDemo() {
        return this.runAction(this.l('log.actionTcpDemo'), async () => {
            const listener = await clickgo.native.net.tcpListen(this.activeTarget, '127.0.0.1:0');
            const client = await clickgo.native.net.tcpConnect(this.activeTarget, listener.localAddr);
            await clickgo.native.net.tcpWrite(this.activeTarget, client.handleId, 'hello from ClickGo .cga TCP!');
            setTimeout(() => {
                clickgo.native.net.tcpClose(this.activeTarget, client.handleId).catch(() => {});
                clickgo.native.net.tcpClose(this.activeTarget, listener.handleId).catch(() => {});
            }, 400);
            return { 'listener': listener, 'client': client };
        });
    }

    onMcpInfo() {
        return this.runAction('mcp.info', () => clickgo.native.invoke(this.activeTarget, 'mcp.info'));
    }

    onMcpCall() {
        return this.runAction(this.l('log.actionMcpCall'), async () => {
            const info = await clickgo.native.invoke(this.activeTarget, 'mcp.info');
            if (!info) {
                return { 'error': 'MCP server not running' };
            }
            const resp = await clickgo.native.net.httpRequest(this.activeTarget, {
                'url': info.url,
                'method': 'POST',
                'headers': {
                    'Authorization': `Bearer ${info.token}`,
                    'Content-Type': 'application/json',
                },
                'body': JSON.stringify({
                    'jsonrpc': '2.0',
                    'id': 1,
                    'method': 'tools/call',
                    'params': { 'name': 'demo_daemon_status', 'arguments': {} },
                }),
            });
            return { 'status': resp.status, 'mcpResponse': JSON.parse(resp.body) };
        });
    }

    onCounterAdd() {
        return this.runAction('ClickGo Shared Command counter.add', () => clickgo.command.execute(this, 'counter.add', { 'amount': 1 }));
    }

}
