use crate::scaffolding::PacketResponse;
use socket2::{Domain, SockAddr, Socket, Type};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::io;
use std::time::Duration;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ClientSession {
    socket: Socket,
}

impl ClientSession {
    pub fn open(address: IpAddr, port: u16) -> io::Result<ClientSession> {
        let socket = Socket::new(
            match address {
                IpAddr::V4(_) => Domain::IPV4,
                IpAddr::V6(_) => Domain::IPV6,
            },
            Type::STREAM,
            None,
        )?;

        socket.set_read_timeout(Some(CONTROL_TIMEOUT))?;
        socket.set_write_timeout(Some(CONTROL_TIMEOUT))?;
        socket.connect_timeout(
            &SockAddr::from(SocketAddr::new(address, port)),
            CONTROL_TIMEOUT,
        )?;

        Ok(ClientSession { socket })
    }

    pub fn send_sync<P>(&mut self, kind: (&str, &str), encoder: P) -> Option<PacketResponse>
    where
        P: FnOnce(&mut Vec<u8>),
    {
        let mut data: Vec<u8> = vec![];

        {
            let length = kind.0.len() + kind.1.len() + 1;
            data.push(length as u8);
            data.reserve(length);

            data.extend_from_slice(kind.0.as_bytes());
            data.push(b':');
            data.extend_from_slice(kind.1.as_bytes());
        }
        {
            let pos = data.len();
            data.resize(pos + 4, 0);

            encoder(&mut data);

            let length = data.len() - pos - size_of::<u32>();
            data[pos..pos + size_of::<u32>()].copy_from_slice(&(length as u32).to_be_bytes());
        }

        match self.exchange(&data) {
            Ok(response @ PacketResponse::Ok { .. }) => Some(response),
            Ok(PacketResponse::Fail { status, .. }) => {
                logging!("ScaffoldingClient", "API {}:{} failed with status {}", kind.0, kind.1, status);
                None
            }
            Err(error) => {
                logging!("ScaffoldingClient", "API {}:{} connection failed: {}", kind.0, kind.1, error);
                None
            }
        }
    }

    fn exchange(&mut self, request: &[u8]) -> io::Result<PacketResponse> {
        self.socket.write_all(request)?;
        self.socket.flush()?;

        let mut header = [0u8; 5];
        self.socket.read_exact(&mut header)?;
        let [status, a, b, c, d] = header;
        let mut data = vec![0u8; u32::from_be_bytes([a, b, c, d]) as usize];
        self.socket.read_exact(&mut data)?;

        Ok(if status == 0 {
            PacketResponse::Ok { data }
        } else {
            PacketResponse::Fail { status, data }
        })
    }
}
