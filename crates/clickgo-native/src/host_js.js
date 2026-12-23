(() => {
    if (window.__CLICKGO_HOST__) {
        return;
    }

    const bridgeUrl = `${__CG_ASSET_ORIGIN__}/__cg_host/invoke`;
    const bridgeSecret = __CG_BRIDGE_SECRET__;
    let bootToken = __CG_BOOT_TOKEN__;
    const listeners = new Map();

    // --- 供 Rust 宿主推送全局或按任务隔离事件的私有分发入口 ---
    Object.defineProperty(window, '__CLICKGO_HOST_DISPATCH__', {
        'value': (eventName, payload, targetTaskId = null) => {
            const set = listeners.get(eventName);
            if (!set) {
                return;
            }
            for (const entry of Array.from(set)) {
                if (targetTaskId !== null && entry.taskId !== null && entry.taskId !== targetTaskId) {
                    continue;
                }
                try {
                    entry.fn(payload);
                }
                catch (err) {
                    console.error('[ClickGoHost] listener error:', eventName, err);
                }
            }
        },
        'writable': false,
        'configurable': false,
        'enumerable': false,
    });

    const host = Object.freeze({
        'protocolVersion': '4.0',
        'meta': Object.freeze({
            'platform': __CG_PLATFORM__,
            'frame': __CG_HAS_FRAME__,
            'update': __CG_CAN_UPDATE__,
        }),
        takeBootToken: () => {
            const token = bootToken;
            bootToken = null;
            return token;
        },
        invoke: async (sessionToken, command, payload = {}) => {
            const resp = await fetch(bridgeUrl, {
                'method': 'POST',
                'headers': {
                    'Content-Type': 'application/json',
                    'X-CG-Host-Secret': bridgeSecret,
                },
                'body': JSON.stringify({
                    'token': sessionToken,
                    'command': command,
                    'payload': payload,
                }),
            });
            const res = await resp.json();
            if (res && res.ok) {
                return res.data;
            }
            const err = new Error(res?.error?.message || 'Host command failed');
            err.code = res?.error?.code || 'INTERNAL_ERROR';
            throw err;
        },
        on: (eventName, handler, taskId = null) => {
            if (typeof handler !== 'function') {
                return () => {};
            }
            let set = listeners.get(eventName);
            if (!set) {
                set = new Set();
                listeners.set(eventName, set);
            }
            const entry = { 'fn': handler, 'taskId': taskId };
            set.add(entry);
            return () => {
                set.delete(entry);
            };
        },
        off: (eventName, handler) => {
            const set = listeners.get(eventName);
            if (!set) {
                return;
            }
            for (const entry of Array.from(set)) {
                if (entry.fn === handler) {
                    set.delete(entry);
                }
            }
        },
    });

    Object.defineProperty(window, '__CLICKGO_HOST__', {
        'value': host,
        'writable': false,
        'configurable': false,
        'enumerable': true,
    });

    // --- 将 WebView 剪贴板 API 路由到原生系统剪贴板，避免 Windows/macOS 弹出浏览器权限提示 ---
    try {
        const nativeReadText = async () => {
            const resp = await fetch(`${__CG_ASSET_ORIGIN__}/__cg_host/clipboard/read`, {
                'method': 'POST',
                'headers': { 'X-CG-Host-Secret': bridgeSecret },
            });
            const res = await resp.json();
            if (res && res.ok) {
                return typeof res.data === 'string' ? res.data : '';
            }
            throw new DOMException(res?.error?.message || 'Clipboard read denied', 'NotAllowedError');
        };
        const nativeWriteText = async (text) => {
            const resp = await fetch(`${__CG_ASSET_ORIGIN__}/__cg_host/clipboard/write`, {
                'method': 'POST',
                'headers': {
                    'Content-Type': 'application/json',
                    'X-CG-Host-Secret': bridgeSecret,
                },
                'body': JSON.stringify({ 'text': String(text ?? '') }),
            });
            const res = await resp.json();
            if (res && res.ok) {
                return;
            }
            throw new DOMException(res?.error?.message || 'Clipboard write denied', 'NotAllowedError');
        };
        const defineClipboardApi = (target) => {
            Object.defineProperty(target, 'readText', {
                'value': nativeReadText,
                'writable': true,
                'configurable': true,
            });
            Object.defineProperty(target, 'writeText', {
                'value': nativeWriteText,
                'writable': true,
                'configurable': true,
            });
        };
        if (typeof Clipboard !== 'undefined' && Clipboard.prototype) {
            defineClipboardApi(Clipboard.prototype);
        }
        if (navigator.clipboard) {
            defineClipboardApi(navigator.clipboard);
        }
    }
    catch {}

    // --- 无边框启动页立即可拖拽和关闭，不依赖远程 ClickGo 运行时是否加载完成 ---
    const callSplashControl = (action) => {
        fetch(`${__CG_ASSET_ORIGIN__}/__cg_host/splash/${action}`, {
            'method': 'POST',
            'headers': { 'X-CG-Host-Secret': bridgeSecret },
        }).catch(() => {});
    };
    window.addEventListener('mousedown', (event) => {
        if (event.button !== 0) {
            return;
        }
        const target = event.target;
        if (!target || typeof target.closest !== 'function') {
            return;
        }
        if (target.closest('#cg-splash-box') && !target.closest('#cg-splash-close')) {
            callSplashControl('drag');
        }
    });
    window.addEventListener('click', (event) => {
        const target = event.target;
        if (target && typeof target.closest === 'function' && target.closest('#cg-splash-close')) {
            callSplashControl('close');
        }
    });

    // --- 非可编辑区域屏蔽默认浏览器右键菜单 ---
    window.addEventListener('contextmenu', (event) => {
        const target = event.target;
        if (target && target.closest && target.closest('input, textarea, [contenteditable="true"]')) {
            return;
        }
        event.preventDefault();
    });

    // --- 阻止拖入本地文件时 WebView 跳转到文件 URL ---
    window.addEventListener('dragover', (event) => {
        if (event.dataTransfer && event.dataTransfer.types && event.dataTransfer.types.includes('Files')) {
            event.preventDefault();
        }
    }, true);
    window.addEventListener('drop', (event) => {
        if (event.dataTransfer && event.dataTransfer.files && event.dataTransfer.files.length > 0) {
            event.preventDefault();
        }
    }, true);
})();
