import * as clickgo from 'clickgo';

const bootConfig = window.__CG_BOOT_CONFIG__ || { 'app': 'app.cga' };
const splashBox = document.getElementById('cg-splash-box');
const splashClose = document.getElementById('cg-splash-close');
const splashBlock = document.getElementById('cg-splash-block');
const splashText = document.getElementById('cg-splash-text');

class DefaultBoot extends clickgo.AbstractBoot {

    async main() {
        const sysId = this._sysId;

        // --- 无边框启动页支持左键拖拽移动与右上角关闭 ---
        if (splashBox) {
            splashBox.addEventListener('mousedown', (event) => {
                if (event.button !== 0 || event.target.closest('#cg-splash-close')) {
                    return;
                }
                clickgo.native.startDragging(sysId).catch(() => {});
            });
        }
        if (splashClose) {
            splashClose.addEventListener('click', () => {
                clickgo.native.close(sysId).catch(() => {});
            });
        }

        let first = true;
        try {
            const taskId = await clickgo.task.run(sysId, bootConfig.app, {
                'notify': false,
                'permissions': ['root'],
                perProgress: (per) => {
                    if (!splashBlock) {
                        return;
                    }
                    if (first) {
                        first = false;
                        splashBlock.style.transitionDuration = '.5s';
                    }
                    splashBlock.style.width = `${Math.round(per * 100)}%`;
                },
                initProgress: (loaded, total, _type, msg) => {
                    if (splashText) {
                        splashText.textContent = `[${loaded}/${total}] ${msg}`;
                    }
                },
            });

            if (typeof taskId !== 'string') {
                if (splashText) {
                    splashText.textContent = `Load failed (${taskId}).`;
                }
                return;
            }
            document.getElementById('cg-splash-main')?.remove();
        }
        catch (err) {
            if (splashText) {
                splashText.textContent = `Start failed: ${err?.message || String(err)}`;
            }
        }
    }

    onFormCreated() {
        document.getElementById('cg-splash-main')?.remove();
    }

    onError(taskId, formId, error, info) {
        if (splashText) {
            splashText.textContent = `[${taskId}/${formId}] ${info}: ${error.message}`;
        }
    }

}

try {
    await clickgo.launcher(new DefaultBoot());
}
catch (err) {
    if (splashText) {
        splashText.textContent = `Runtime failed: ${err?.message || String(err)}`;
    }
}
