use {
    anyhow::Result,
    clap::{value_parser, Arg, Command},
    rtmp::session::client_session::{ClientSession, ClientSessionType},
    rtmp::utils::RtmpUrlParser,
    std::env,
    std::process::exit,
    std::sync::Arc,
    tokio::net::TcpStream,
    tokio::signal,
    tokio::time::Duration,
    xiu_core::hub::Hub,
};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let mut cmd = Command::new("pprtmp")
        .bin_name("pprtmp")
        .version("0.1.0")
        .author("HarlanC <contact@openmedia.rs>")
        .about("pull and push rtmp!!!")
        .arg(
            Arg::new("pullrtmp")
                .long("pull_rtmp_url")
                .short('i')
                .value_name("path")
                .help("Specify the pull rtmp url.")
                .value_parser(value_parser!(String))
                .required(true),
        )
        .arg(
            Arg::new("pushrtmp")
                .long("push_rtmp_url")
                .short('o')
                .value_name("path")
                .help("Specify the push rtmp url.")
                .value_parser(value_parser!(String))
                .required(true),
        );

    let args: Vec<String> = env::args().collect();
    if 1 == args.len() {
        cmd.print_help()?;
        return Ok(());
    }
    let matches = cmd.clone().get_matches();
    let pull_rtmp_url = matches.get_one::<String>("pullrtmp").unwrap().clone();
    let push_rtmp_url = matches.get_one::<String>("pushrtmp").unwrap().clone();

    let hub = Hub::new();

    let mut pull_parser = RtmpUrlParser::new(pull_rtmp_url);
    if let Err(err) = pull_parser.parse_url() {
        tracing::error!("err: {err}");
    }
    pull_parser.append_port(String::from("1935"));
    let stream1 = TcpStream::connect(pull_parser.host_with_port.clone()).await?;
    let mut pull_client_session = ClientSession::new(
        stream1,
        ClientSessionType::Pull,
        pull_parser.host_with_port,
        pull_parser.app_name.clone(),
        pull_parser.stream_name_with_query,
        Arc::clone(&hub),
        1,
    );
    tokio::spawn(async move {
        if let Err(err) = pull_client_session.run().await {
            tracing::error!("pull_client_session as pull client run error: {err}");
        }
    });

    tokio::time::sleep(Duration::from_secs(2)).await;

    let mut push_parser = RtmpUrlParser::new(push_rtmp_url);
    if let Err(err) = push_parser.parse_url() {
        tracing::error!("err: {err}");
    }
    push_parser.append_port(String::from("1935"));
    let stream2 = TcpStream::connect(push_parser.host_with_port.clone()).await?;
    let mut push_client_session = ClientSession::new(
        stream2,
        ClientSessionType::Push,
        push_parser.host_with_port,
        push_parser.app_name,
        push_parser.stream_name_with_query,
        hub,
        1,
    );

    push_client_session.subscribe(pull_parser.app_name, pull_parser.stream_name);
    tokio::spawn(async move {
        if let Err(err) = push_client_session.run().await {
            tracing::error!("push_client_session as push client run error: {err}");
            exit(0);
        }
    });

    signal::ctrl_c().await?;
    Ok(())
}
