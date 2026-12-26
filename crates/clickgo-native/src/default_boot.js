const bootConfig = window.__CG_BOOT_CONFIG__ || { 'app': 'app.cga' };
const splashBlock = document.getElementById('cg-splash-block');
const splashText = document.getElementById('cg-splash-text');
const splashLoading = document.querySelector('#cg-splash-box .loading');

const showSplashError = (message) => {
    if (splashLoading) {
        splashLoading.style.display = 'none';
    }
    if (splashBlock) {
        splashBlock.dataset.cgDriven = '1';
    }
    if (splashText) {
        splashText.textContent = message;
    }
};

const slowHintTimer = window.setTimeout(() => {
    if (splashBlock && splashBlock.dataset.cgDriven !== '1' && splashText) {
        splashText.textContent = 'Still loading ClickGo runtime...';
    }
}, 12000);

try {
    // --- 动态导入 ClickGo，避免远程 CDN 网络波动导致静态导入静默中断而无错误反馈 ---
    const clickgo = await import('clickgo');
    window.clearTimeout(slowHintTimer);

    class DefaultBoot extends clickgo.AbstractBoot {

        async main() {
            const sysId = this._sysId;

            if (splashBlock) {
                splashBlock.dataset.cgDriven = '1';
                splashBlock.style.transitionDuration = '.35s';
                splashBlock.style.width = '60%';
            }
            try {
                const taskId = await clickgo.task.run(sysId, bootConfig.app, {
                    'notify': false,
                    'permissions': ['root'],
                    perProgress: (per) => {
                        if (!splashBlock) {
                            return;
                        }
                        const clamped = Math.max(0, Math.min(1, Number(per) || 0));
                        splashBlock.style.width = `${60 + Math.round(clamped * 40)}%`;
                    },
                    initProgress: (loaded, total, _type, msg) => {
                        if (splashText) {
                            splashText.textContent = `[${loaded}/${total}] ${msg}`;
                        }
                    },
                });

                if (typeof taskId !== 'string') {
                    showSplashError(`Load failed (${taskId}).`);
                    return;
                }
                document.getElementById('cg-splash-main')?.remove();
            }
            catch (err) {
                showSplashError(`Start failed: ${err?.message || String(err)}`);
            }
        }

        onFormShowChanged(_taskId, _formId, state) {
            if (state) {
                document.getElementById('cg-splash-main')?.remove();
            }
        }

        onError(taskId, formId, error, info) {
            showSplashError(`[${taskId}/${formId}] ${info}: ${error.message}`);
        }

    }

    await clickgo.launcher(new DefaultBoot());
}
catch (err) {
    window.clearTimeout(slowHintTimer);
    showSplashError(`Runtime load failed: ${err?.message || String(err)}`);
}
