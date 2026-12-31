//! SOCKS5 client (RFC 1928, passwords RFC 1929), for Tor and SSH tunnels.

use anyhow::{bail, Context, Result};
use std::str::FromStr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `[socks5://][user:password@]host[:port]`
#[derive(Clone, PartialEq)]
pub struct Proxy {
    host: String,
    port: u16,
    login: Option<(String, String)>,
}

impl std::fmt::Debug for Proxy {
    /// Without the password: the config of a connection can end up in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "socks5://{}:{}", self.host, self.port)
    }
}

impl FromStr for Proxy {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let rest = match s.split_once("://") {
            Some(("socks5" | "socks5h", r)) => r,
            Some((kind, _)) => bail!("proxy type {kind} is not supported, only socks5"),
            None => s,
        };
        let (login, addr) = match rest.rsplit_once('@') {
            Some((l, a)) => {
                let (u, p) = l.split_once(':').unwrap_or((l, ""));
                if u.is_empty() || u.len() > 255 || p.len() > 255 { bail!("proxy user or password has a wrong length"); }
                (Some((u.to_owned(), p.to_owned())), a)
            }
            None => (None, rest),
        };
        let addr = addr.trim_end_matches('/');
        let (host, port) = match addr.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') || h.ends_with(']') => (h, p.parse().context("proxy port")?),
            _ => (addr, 1080),
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() { bail!("proxy has no host"); }
        Ok(Self { host: host.to_owned(), port, login })
    }
}

impl Proxy {
    /// A connection to `host:port` through the proxy, which also resolves
    /// the name.
    pub async fn connect(&self, host: &str, port: u16) -> Result<TcpStream> {
        let mut s = TcpStream::connect((self.host.as_str(), self.port)).await
            .with_context(|| format!("proxy {self:?}"))?;
        let greeting: &[u8] = if self.login.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
        s.write_all(greeting).await?;
        let mut r = [0u8; 2];
        s.read_exact(&mut r).await.context("proxy closed the connection")?;
        match (r, &self.login) {
            ([5, 0], _) => {}
            ([5, 2], Some((user, password))) => {
                let mut m = vec![1, user.len() as u8];
                m.extend(user.as_bytes());
                m.push(password.len() as u8);
                m.extend(password.as_bytes());
                s.write_all(&m).await?;
                s.read_exact(&mut r).await?;
                if r[1] != 0 { bail!("the proxy refused the user name or password"); }
            }
            ([5, _], _) => bail!("the proxy wants a login"),
            _ => bail!("{self:?} is not a SOCKS5 proxy"),
        }
        let mut m = vec![5, 1, 0];
        match host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(a)) => { m.push(1); m.extend(a.octets()); }
            Ok(std::net::IpAddr::V6(a)) => { m.push(4); m.extend(a.octets()); }
            Err(_) => {
                if host.len() > 255 { bail!("host name too long"); }
                m.push(3);
                m.push(host.len() as u8);
                m.extend(host.as_bytes());
            }
        }
        m.extend(port.to_be_bytes());
        s.write_all(&m).await?;
        let mut h = [0u8; 4];
        s.read_exact(&mut h).await.context("proxy closed the connection")?;
        if h[1] != 0 {
            bail!("proxy: {}", match h[1] {
                2 => "not allowed", 3 => "network unreachable", 4 => "host unreachable",
                5 => "connection refused", 6 => "timed out", _ => "connection failed",
            });
        }
        // The address the proxy uses; not needed.
        let len = match h[3] {
            1 => 4,
            4 => 16,
            3 => s.read_u8().await? as usize,
            _ => bail!("proxy sent a wrong answer"),
        };
        s.read_exact(&mut vec![0u8; len + 2]).await?;
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn addresses() {
        let p = |s: &str| s.parse::<Proxy>();
        assert_eq!(p("127.0.0.1:9050").unwrap(), Proxy { host: "127.0.0.1".into(), port: 9050, login: None });
        assert_eq!(p("socks5://[::1]:9150/").unwrap(), Proxy { host: "::1".into(), port: 9150, login: None });
        let l = p("socks5h://me:p@ss:w@tor").unwrap();
        assert_eq!((l.host.as_str(), l.port, l.login.clone()), ("tor", 1080, Some(("me".into(), "p@ss:w".into()))));
        assert_eq!(format!("{l:?}"), "socks5://tor:1080", "no password in logs");
        for bad in ["", "http://x:1", "x:port", ":p@x", "socks5://"] { assert!(p(bad).is_err(), "{bad}"); }
    }

    async fn serve(l: TcpListener, method: u8, code: u8) -> Vec<u8> {
        let (mut s, _) = l.accept().await.unwrap();
        let mut head = [0u8; 2];
        s.read_exact(&mut head).await.unwrap();
        let mut seen = vec![0; head[1] as usize];
        s.read_exact(&mut seen).await.unwrap();
        s.write_all(&[5, method]).await.unwrap();
        if method == 2 {
            let mut b = [0u8; 9]; // 1 2 me 4 pass
            s.read_exact(&mut b).await.unwrap();
            seen.extend(b);
            s.write_all(&[1, 0]).await.unwrap();
        }
        let mut b = [0u8; 5];
        s.read_exact(&mut b).await.unwrap();
        let mut rest = vec![0; b[4] as usize + 2];
        s.read_exact(&mut rest).await.unwrap();
        seen.extend(b);
        seen.extend(rest);
        s.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
        s.write_all(b"hello").await.unwrap();
        seen
    }

    #[tokio::test]
    async fn connects_by_name_with_a_login() {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let server = tokio::spawn(serve(l, 2, 0));
        let proxy: Proxy = format!("me:pass@127.0.0.1:{port}").parse().unwrap();
        let mut s = proxy.connect("irc.onion", 6697).await.unwrap();
        let mut b = [0u8; 5];
        s.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"hello", "nothing of the stream is lost");
        let mut want = vec![0, 2, 1, 2, b'm', b'e', 4, b'p', b'a', b's', b's', 5, 1, 0, 3, 9];
        want.extend(b"irc.onion");
        want.extend(6697u16.to_be_bytes());
        assert_eq!(server.await.unwrap(), want);
    }

    #[tokio::test]
    async fn says_why_it_failed() {
        for (method, code, want) in [(0, 5, "connection refused"), (0xff, 0, "wants a login")] {
            let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = l.local_addr().unwrap().port();
            tokio::spawn(serve(l, method, code));
            let proxy: Proxy = format!("127.0.0.1:{port}").parse().unwrap();
            let e = proxy.connect("irc.example", 6667).await.unwrap_err().to_string();
            assert!(e.contains(want), "{e}");
        }
    }
}
