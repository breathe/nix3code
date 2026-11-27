mod localapi;

use std::net::SocketAddr;

use localapi::{Endpoint, Error};
use tokio::net::{TcpListener, TcpStream};

const USAGE: &str = "usage: tailscale-whois [self-test | listen [port] | whois <ip:port>]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let ep = Endpoint::discover().await?;
    match ep {
        Endpoint::Unix(ref p) => eprintln!("LocalAPI: unix socket {}", p.display()),
        Endpoint::Tcp { port, .. } => eprintln!("LocalAPI: 127.0.0.1:{port} (token auth)"),
    }

    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] | ["self-test"] => self_test(&ep).await,
        ["listen"] => listen(&ep, 0).await,
        ["listen", port] => listen(&ep, port.parse()?).await,
        ["whois", addr] => {
            print_peer(&ep, addr.parse()?).await;
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

/// Bind on our own tailnet IPv4, dial it from this machine, and whois the accepted peer.
async fn self_test(ep: &Endpoint) -> Result<(), Error> {
    let listener = bind_tailnet(ep, 0).await?;
    let target = listener.local_addr()?;
    let (client, accepted) = tokio::join!(TcpStream::connect(target), listener.accept());
    let _client = client?;
    let (_conn, remote) = accepted?;
    eprintln!("accepted connection from {remote}");
    print_peer(ep, remote).await;
    Ok(())
}

/// Accept connections on the tailnet address and whois each one, for testing from another device.
async fn listen(ep: &Endpoint, port: u16) -> Result<(), Error> {
    let listener = bind_tailnet(ep, port).await?;
    eprintln!("listening on {}", listener.local_addr()?);
    loop {
        let (_conn, remote) = listener.accept().await?;
        eprintln!("accepted connection from {remote}");
        print_peer(ep, remote).await;
    }
}

async fn bind_tailnet(ep: &Endpoint, port: u16) -> Result<TcpListener, Error> {
    let ip = ep
        .self_ips()
        .await?
        .into_iter()
        .find(|ip| ip.is_ipv4())
        .ok_or("this node has no tailnet IPv4 address")?;
    Ok(TcpListener::bind((ip, port)).await?)
}

async fn print_peer(ep: &Endpoint, addr: SocketAddr) {
    match ep.whois(addr).await {
        Ok(p) => println!("login={} node={} tags={:?}", p.login, p.node, p.tags),
        Err(e) => println!("whois {addr} failed: {e}"),
    }
}
