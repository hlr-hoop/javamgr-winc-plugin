//! 用 Winc 自己的清单解析器校验 plugin.json：解析失败打印原因，成功打印报告的问题。

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args
        .get(1)
        .expect("usage: manifest-check <plugin.json 路径> [winc版本]");
    let version = args.get(2).map(String::as_str).unwrap_or("0.3.1030");
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            eprintln!("读取失败: {err}");
            std::process::exit(2);
        }
    };
    match winc_config::plugin::Plugin::parse(&text, version) {
        Ok(plugin) => {
            println!("解析成功");
            println!("  id: {}", plugin.id);
            println!("  name: {}", plugin.name);
            println!("  version: {}", plugin.version);
            println!("  compatible({version}): {}", plugin.compatible);
            println!("  permissions: {} 项", plugin.permissions.len());
            println!(
                "  main.command: {}",
                plugin
                    .main
                    .as_ref()
                    .map(|m| m.command.clone())
                    .unwrap_or_else(|| "(无)".into())
            );
            println!("  pages: {}  buttons: {}", plugin.pages.len(), plugin.buttons.len());
            println!("  settings: {} 项", plugin.settings.len());
            std::process::exit(0);
        }
        Err(reason) => {
            eprintln!("解析失败: {reason}");
            std::process::exit(1);
        }
    }
}
