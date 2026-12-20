#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let is_bundled_app = clickgo_native::find_bundled_web_root().is_some();
    let web_root = clickgo_native::resolve_default_web_root();
    let mut builder = clickgo_native::ClickGoApp::builder().web_root(web_root);

    // Only honor `--mount` overrides in standalone universal-shell / dev runner mode.
    // Packaged apps with an adjacent bundled `web/manifest.json` must ignore external mount args.
    if !is_bundled_app {
        let args: Vec<String> = std::env::args().collect();
        let mut idx = 1;
        while idx < args.len() {
            let spec = if args[idx] == "--mount" {
                idx += 1;
                args.get(idx).map(String::as_str)
            } else {
                args[idx].strip_prefix("--mount=")
            };
            if let Some(pair) = spec
                && let Some((prefix, root)) = pair.split_once('=')
            {
                builder = builder.mount(prefix, root);
            }
            idx += 1;
        }
    }

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("ClickGo Native Shell error: {err}");
        std::process::exit(1);
    }
}
