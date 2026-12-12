use anyhow::Result;
use feno_mcp_forgejo::Forgejo;

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args_os().any(|arg| arg == "--tools-json") {
        println!("{}", serde_json::to_string(&Forgejo::tools())?);
        return Ok(());
    }
    feno_plugin_sdk::init_tracing();
    feno_plugin_sdk::serve_tools_events(Forgejo::from_env()?).await
}
