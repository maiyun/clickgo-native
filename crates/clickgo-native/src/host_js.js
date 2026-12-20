(() => {
    if (window.__CLICKGO_HOST__) {
        return;
    }

    const bridgeUrl = `${__CG_ASSET_ORIGIN__}/__cg_host/invoke`;
    const bridgeSecret = __CG_BRIDGE_SECRET__;
    let bootToken = __CG_BOOT_TOKEN__;
    const listeners = new Map();

    // Private dispatch hook invoked by the Rust host to push global or task-scoped events.
    Object.defineProperty(window, '__CLICKGO_HOST_DISPATCH__', {
        value: (eventName, payload, targetTaskId = null) => {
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
        writable: false,
        configurable: false,
        enumerable: false,
    });

    const host = Object.freeze({
        protocolVersion: '4.0',
        meta: Object.freeze({
            platform: __CG_PLATFORM__,
            frame: __CG_HAS_FRAME__,
        }),
        takeBootToken() {
            const token = bootToken;
            bootToken = null;
            return token;
        },
        async invoke(sessionToken, command, payload = {}) {
            const resp = await fetch(bridgeUrl, {
                method: 'POST',
                headers: {
                    'Content-Type': 'application/json',
                    'X-CG-Host-Secret': bridgeSecret,
                },
                body: JSON.stringify({
                    token: sessionToken,
                    command,
                    payload,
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
        on(eventName, handler, taskId = null) {
            if (typeof handler !== 'function') {
                return () => {};
            }
            let set = listeners.get(eventName);
            if (!set) {
                set = new Set();
                listeners.set(eventName, set);
            }
            const entry = { fn: handler, taskId };
            set.add(entry);
            return () => {
                set.delete(entry);
            };
        },
        off(eventName, handler) {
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
        value: host,
        writable: false,
        configurable: false,
        enumerable: true,
    });

    // Route WebView navigator.clipboard.{readText,writeText} to the native OS clipboard so
    // Windows WebView2 and macOS WKWebView never pop up browser origin permission prompts.
    try {
        const nativeReadText = async () => {
            const resp = await fetch(`${__CG_ASSET_ORIGIN__}/__cg_host/clipboard/read`, {
                method: 'POST',
                headers: { 'X-CG-Host-Secret': bridgeSecret },
            });
            const res = await resp.json();
            if (res && res.ok) {
                return typeof res.data === 'string' ? res.data : '';
            }
            throw new DOMException(res?.error?.message || 'Clipboard read denied', 'NotAllowedError');
        };
        const nativeWriteText = async (text) => {
            const resp = await fetch(`${__CG_ASSET_ORIGIN__}/__cg_host/clipboard/write`, {
                method: 'POST',
                headers: {
                    'Content-Type': 'application/json',
                    'X-CG-Host-Secret': bridgeSecret,
                },
                body: JSON.stringify({ text: String(text ?? '') }),
            });
            const res = await resp.json();
            if (res && res.ok) {
                return;
            }
            throw new DOMException(res?.error?.message || 'Clipboard write denied', 'NotAllowedError');
        };
        if (typeof Clipboard !== 'undefined' && Clipboard.prototype) {
            Object.defineProperty(Clipboard.prototype, 'readText', {
                value: nativeReadText,
                writable: true,
                configurable: true,
            });
            Object.defineProperty(Clipboard.prototype, 'writeText', {
                value: nativeWriteText,
                writable: true,
                configurable: true,
            });
        }
        if (navigator.clipboard) {
            Object.defineProperty(navigator.clipboard, 'readText', {
                value: nativeReadText,
                writable: true,
                configurable: true,
            });
            Object.defineProperty(navigator.clipboard, 'writeText', {
                value: nativeWriteText,
                writable: true,
                configurable: true,
            });
        }
    }
    catch {}

    // Reveal the initially-hidden window right after the first painted frame (without waiting
    // for remote CDN module scripts) so Windows WebView2 never flashes a blank white screen.
    try {
        let revealed = false;
        const notifyReady = () => {
            if (revealed) {
                return;
            }
            revealed = true;
            fetch(`${__CG_ASSET_ORIGIN__}/__cg_host/window/ready`, {
                method: 'POST',
                headers: { 'X-CG-Host-Secret': bridgeSecret },
            }).catch(() => {});
        };
        const scheduleReveal = () => {
            requestAnimationFrame(() => requestAnimationFrame(notifyReady));
        };
        if (document.body && document.body.childNodes.length > 0) {
            scheduleReveal();
        }
        else {
            const obs = new MutationObserver(() => {
                if (document.body && document.body.childNodes.length > 0) {
                    obs.disconnect();
                    scheduleReveal();
                }
            });
            obs.observe(document.documentElement || document, { childList: true, subtree: true });
            window.addEventListener('DOMContentLoaded', () => {
                obs.disconnect();
                scheduleReveal();
            }, { once: true });
        }
    }
    catch {}

    // Disable default browser context menu outside editable inputs so the app feels native.
    window.addEventListener('contextmenu', (event) => {
        const target = event.target;
        if (target && target.closest && target.closest('input, textarea, [contenteditable="true"]')) {
            return;
        }
        event.preventDefault();
    });

    // Prevent WebView from navigating away when users drop local files onto the window.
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
