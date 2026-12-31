//! 官方平台插件的安装包构建和 JSON-RPC 进程入口。

use std::{
    io::{self, IsTerminal, Read},
    path::Path,
    process::ExitCode,
};

use anycon_plugins::plugin::{configure_telegram_webhook, Connection, Platform, TelegramSetupError};
use anycon_protocol::{
    integration::{IntegrationPluginInitialize, IntegrationPluginOpened, INTEGRATION_PLUGIN_PROTOCOL},
    ErrorCode, RpcError, RpcMessage, RpcRequest,
};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const FRAME_LIMIT: usize = 2 * 1024 * 1024;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mode = args.first().and_then(|s| s.to_str());
    let platform = args.get(1).and_then(|s| s.to_str()).and_then(Platform::parse);
    match (mode, platform, args.len()) {
        (Some("package"), Some(platform), 3) => match package(platform, Path::new(&args[2])) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Could not create the package: {error}");
                ExitCode::FAILURE
            }
        },
        (Some("run"), Some(platform), 2) => match serve(platform).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        },
        (Some("telegram-webhook"), _, 1) => run_telegram_setup(false).await,
        (Some("telegram-webhook"), _, 2) if args[1] == "--replace-existing" => run_telegram_setup(true).await,
        (Some("telegram-webhook"), _, 2) if args[1] == "--help" => {
            eprintln!("Usage: anycon-plugins telegram-webhook [--replace-existing]");
            eprintln!(
                "Pipe a JSON object with callback_url, bot_token, and secret_token. Pending updates are retained."
            );
            eprintln!(
                "Use --replace-existing only after reviewing the new callback URL and confirming the replacement."
            );
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!(
                "Usage: anycon-plugins package <github|gitlab|feishu-custom|feishu-app|telegram> <new-directory>"
            );
            eprintln!("       anycon-plugins telegram-webhook --help");
            ExitCode::from(2)
        }
    }
}

async fn run_telegram_setup(replace: bool) -> ExitCode {
    let result = read_telegram_settings();
    let result = match result {
        Ok(settings) => {
            configure_telegram_webhook(&settings.callback_url, &settings.bot_token, &settings.secret_token, replace)
                .await
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => {
            println!("Telegram callback registered.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TelegramSettings {
    callback_url: String,
    bot_token: String,
    secret_token: String,
}

fn read_telegram_settings() -> Result<TelegramSettings, TelegramSetupError> {
    if io::stdin().is_terminal() {
        return Err(TelegramSetupError::Invalid);
    }
    let mut input = Vec::new();
    io::stdin().lock().take(8193).read_to_end(&mut input).map_err(|_| TelegramSetupError::Invalid)?;
    if input.len() > 8192 {
        return Err(TelegramSetupError::Invalid);
    }
    serde_json::from_slice(&input).map_err(|_| TelegramSetupError::Invalid)
}

fn package(platform: Platform, destination: &Path) -> io::Result<()> {
    let executable = std::env::current_exe()?;
    std::fs::create_dir(destination)?;
    let entry = if cfg!(windows) { "platform-plugin.exe" } else { "platform-plugin" };
    std::fs::copy(executable, destination.join(entry))?;
    let manifest = platform.manifest().replace("entry = \"platform-plugin\"", &format!("entry = \"{entry}\""));
    std::fs::write(destination.join("plugin.toml"), manifest)
}

async fn serve(platform: Platform) -> io::Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut initialized = false;
    let mut connection = None;
    let mut frame = Vec::new();

    loop {
        frame.clear();
        let read = (&mut input).take((FRAME_LIMIT + 1) as u64).read_until(b'\n', &mut frame).await?;
        if read == 0 {
            return Ok(());
        }
        if read > FRAME_LIMIT || !frame.ends_with(b"\n") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let request: RpcRequest = serde_json::from_slice(&frame).map_err(|_| io::ErrorKind::InvalidData)?;
        if request.jsonrpc != "2.0" {
            return Err(io::ErrorKind::InvalidData.into());
        }

        let shutdown = initialized && request.method == "plugin.shutdown";
        let response = process(platform, &mut initialized, &mut connection, request).await;
        output.write_all(&response.encode()).await?;
        output.write_all(b"\n").await?;
        output.flush().await?;
        if shutdown {
            return Ok(());
        }
    }
}

async fn process(
    platform: Platform,
    initialized: &mut bool,
    connection: &mut Option<Connection>,
    request: RpcRequest,
) -> RpcMessage {
    let RpcRequest { id, method, params, .. } = request;
    let invalid = || RpcMessage::error(id.clone(), RpcError::new(ErrorCode::Invalid, "invalid plugin request"));
    let forbidden =
        || RpcMessage::error(id.clone(), RpcError::new(ErrorCode::Forbidden, "plugin request is not available"));
    match method.as_str() {
        "plugin.initialize" if !*initialized => {
            let Ok(input) = serde_json::from_value::<IntegrationPluginInitialize>(params) else {
                return invalid();
            };
            if input.protocol != INTEGRATION_PLUGIN_PROTOCOL || input.plugin_id != platform.id() {
                return forbidden();
            }
            *initialized = true;
            RpcMessage::result(id, input)
        }
        "connection.open" if *initialized && connection.is_none() => {
            let Ok(input) = serde_json::from_value(params) else {
                return invalid();
            };
            let Ok((opened, account_id)) = Connection::open(platform, input) else {
                return invalid();
            };
            *connection = Some(opened);
            RpcMessage::result(id, IntegrationPluginOpened { account_id: Some(account_id) })
        }
        "webhook.handle" if connection.is_some() => match serde_json::from_value(params) {
            Ok(input) => RpcMessage::result(id, connection.as_ref().unwrap().webhook(input)),
            Err(_) => invalid(),
        },
        "receive.poll" if connection.as_ref().is_some_and(Connection::polls) => match serde_json::from_value(params) {
            Ok(input) => match connection.as_mut().unwrap().poll(input).await {
                Ok(result) => RpcMessage::result(id, result),
                Err(error) => RpcMessage::error(id, RpcError::new(ErrorCode::Internal, error.to_string())),
            },
            Err(_) => invalid(),
        },
        "delivery.send" if connection.is_some() => match serde_json::from_value(params) {
            Ok(input) => RpcMessage::result(id, connection.as_ref().unwrap().send(input).await),
            Err(_) => invalid(),
        },
        "plugin.ping" | "plugin.shutdown" if *initialized => RpcMessage::result(id, json!({})),
        _ => forbidden(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(
        platform: Platform,
        connection: &mut Option<Connection>,
        method: &str,
        params: serde_json::Value,
    ) -> String {
        let request = serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})).unwrap();
        String::from_utf8(process(platform, &mut true, connection, request).await.encode()).unwrap()
    }

    #[tokio::test]
    async fn receive_poll_is_available_only_to_a_polling_connection() {
        let poll = || json!({"cursor":null});
        let mut connection = None;
        let open = json!({
            "connection_id":"synthetic",
            "capabilities":["reply.text"],
            "config":{"base_url":"https://gitlab.example.com","project_id":"12"},
            "secrets":{"access_token":"glpat-synthetic"},
        });
        assert!(call(Platform::GitLab, &mut connection, "receive.poll", poll()).await.contains("not available"));
        assert!(call(Platform::GitLab, &mut connection, "connection.open", open).await.contains("account_id"));
        assert!(call(Platform::GitLab, &mut connection, "receive.poll", poll()).await.contains("not available"));
    }
}
