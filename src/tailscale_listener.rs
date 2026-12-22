//! Linux host-client mode. The Router never enrolls a node or changes daemon settings.
use std::net::SocketAddr;
use tokio::net::TcpSocket;

#[cfg(target_os = "linux")]
mod linux {
    use serde::Deserialize;
    use std::{io, net::IpAddr, path::Path, time::Duration};
    use tokio::net::TcpSocket;

    const STATUS_URL: &str = "http://local-tailscaled.sock/localapi/v0/status?peers=false";
    const MAX_STATUS: usize = 256 * 1024;
    const STATUS_ERROR: &str = "cannot read Tailscale status from the local daemon";
    const ADDRESS_ERROR: &str =
        "the running local Tailscale node does not own the configured address";

    #[derive(Deserialize)]
    struct Status {
        #[serde(rename = "BackendState")]
        backend: String,
        #[serde(rename = "TailscaleIPs")]
        addresses: Vec<IpAddr>,
    }

    pub(super) async fn require_address(path: &Path, address: IpAddr) -> Result<(), io::Error> {
        let failure = |_| io::Error::other(STATUS_ERROR);
        let client = reqwest::Client::builder()
            .unix_socket(path.to_path_buf())
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(failure)?;
        let mut response = client.get(STATUS_URL).send().await.map_err(failure)?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|size| size > MAX_STATUS as u64)
        {
            return Err(io::Error::other(STATUS_ERROR));
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(failure)? {
            if chunk.len() > MAX_STATUS - data.len() {
                return Err(io::Error::other(STATUS_ERROR));
            }
            data.extend_from_slice(&chunk);
        }
        let status: Status =
            serde_json::from_slice(&data).map_err(|_| io::Error::other(STATUS_ERROR))?;
        if status.backend != "Running" || !status.addresses.contains(&address) {
            return Err(io::Error::other(ADDRESS_ERROR));
        }
        Ok(())
    }

    pub(super) fn host_socket(device: &[u8]) -> Result<TcpSocket, io::Error> {
        let socket = TcpSocket::new_v4()?;
        socket.bind_device(Some(device)).map_err(|_| {
            io::Error::other("cannot bind Tailscale listener to the Linux tailscale0 interface")
        })?;
        // Like Tokio's normal listener, allow rebinding while closed connections remain in TIME_WAIT.
        socket.set_reuseaddr(true)?;
        Ok(socket)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpStream, UnixListener},
        };

        #[tokio::test]
        async fn device_bound_listener_restarts_after_serving_a_connection() {
            tokio::time::timeout(Duration::from_secs(5), async {
                let socket = host_socket(b"lo").unwrap();
                socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
                let listener = socket.listen(16).unwrap();
                let address = listener.local_addr().unwrap();

                let mut client = TcpStream::connect(address).await.unwrap();
                client.write_all(b"request").await.unwrap();
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = [0; 7];
                connection.read_exact(&mut request).await.unwrap();
                assert_eq!(&request, b"request");
                connection.write_all(b"response").await.unwrap();
                // Close the server write side first so the accepted socket holds TIME_WAIT.
                connection.shutdown().await.unwrap();
                let mut response = Vec::new();
                client.read_to_end(&mut response).await.unwrap();
                assert_eq!(response, b"response");
                client.shutdown().await.unwrap();
                assert_eq!(connection.read(&mut request).await.unwrap(), 0);
                drop(connection);
                drop(listener);

                let replacement = host_socket(b"lo").unwrap();
                replacement.bind(address).expect("rebind after shutdown");
                let listener = replacement.listen(16).unwrap();
                let duplicate = host_socket(b"lo").unwrap();
                assert_eq!(
                    duplicate.bind(address).unwrap_err().kind(),
                    io::ErrorKind::AddrInUse
                );
                let _client = TcpStream::connect(address).await.unwrap();
                listener.accept().await.unwrap();
            })
            .await
            .expect("listener lifecycle timed out");
        }

        #[tokio::test]
        async fn validates_the_daemons_exact_address_over_its_unix_socket() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s");
            let listener = UnixListener::bind(&path).unwrap();
            let address = "100.127.255.254".parse::<IpAddr>().unwrap();
            let reply = tokio::spawn(async move {
                for body in [
                    r#"{"BackendState":"Running","TailscaleIPs":["100.127.255.254"]}"#,
                    r#"{"BackendState":"Running","TailscaleIPs":["100.127.255.253"]}"#,
                    r#"{"BackendState":"Stopped","TailscaleIPs":["100.127.255.254"]}"#,
                    r#"{"BackendState":"Running","TailscaleIPs":null}"#,
                ] {
                    let mut conn = listener.accept().await.unwrap().0;
                    let mut bytes = Vec::new();
                    while !bytes.ends_with(b"\r\n\r\n") {
                        bytes.push(conn.read_u8().await.unwrap());
                        assert!(bytes.len() < 2048);
                    }
                    assert!(bytes.starts_with(b"GET /localapi/v0/status?peers=false HTTP/1.1\r\n"));
                    assert!(
                        String::from_utf8(bytes)
                            .unwrap()
                            .to_ascii_lowercase()
                            .contains("\r\nhost: local-tailscaled.sock\r\n")
                    );
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    conn.write_all(response.as_bytes()).await.unwrap();
                }
            });
            require_address(&path, address).await.unwrap();
            for expected in [ADDRESS_ERROR, ADDRESS_ERROR, STATUS_ERROR] {
                assert_eq!(
                    require_address(&path, address)
                        .await
                        .unwrap_err()
                        .to_string(),
                    expected
                );
            }
            reply.await.unwrap();
            assert_eq!(
                require_address(&path, address)
                    .await
                    .unwrap_err()
                    .to_string(),
                STATUS_ERROR
            );
        }
    }
}

pub(crate) async fn bind(address: SocketAddr) -> std::io::Result<TcpSocket> {
    #[cfg(target_os = "linux")]
    {
        linux::require_address(
            std::path::Path::new("/var/run/tailscale/tailscaled.sock"),
            address.ip(),
        )
        .await?;
        let socket = linux::host_socket(b"tailscale0")?;
        socket.bind(address).map_err(|_| {
            std::io::Error::other("cannot bind the configured Tailscale IPv4 address and port")
        })?;
        Ok(socket)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = address;
        Err(std::io::Error::other(
            "Tailscale listener mode requires Linux with a host tailscaled daemon",
        ))
    }
}
