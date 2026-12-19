use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STATUS_PACKET: u32 = 1_048_576;

pub fn is_reachable(address: SocketAddr) -> bool {
    modern_status(address).unwrap_or(false) || legacy_status(address).unwrap_or(false)
}

fn connect(address: SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&address, PROBE_TIMEOUT)?;
    stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    Ok(stream)
}

fn modern_status(address: SocketAddr) -> io::Result<bool> {
    let mut stream = connect(address)?;
    let [hi, lo] = address.port().to_be_bytes();
    // Protocol -1 queries status without tying to a specific game version
    stream.write_all(&[
        19, 0, 255, 255, 255, 255, 15, 9, b'l', b'o', b'c', b'a', b'l', b'h', b'o', b's', b't', hi,
        lo, 1, 1, 0,
    ])?;
    let size = read_var_int(&mut stream)?;
    if !(3..=MAX_STATUS_PACKET).contains(&size) {
        return Ok(false);
    }
    let mut payload = stream.take(u64::from(size));
    if read_var_int(&mut payload)? != 0 {
        return Ok(false);
    }
    let json_size = read_var_int(&mut payload)?;
    if json_size == 0 || u64::from(json_size) != payload.limit() {
        return Ok(false);
    }

    let mut prefix = [0];
    payload.read_exact(&mut prefix)?;
    Ok(prefix[0] == b'{')
}

fn legacy_status(address: SocketAddr) -> io::Result<bool> {
    let mut stream = connect(address)?;
    stream.write_all(&[0xfe])?;
    let mut response = [0];
    stream.read_exact(&mut response)?;
    Ok(response[0] == 0xff)
}

fn read_var_int(stream: &mut impl Read) -> io::Result<u32> {
    let mut value = 0;
    for shift in (0..32).step_by(7) {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        if shift == 28 && byte[0] > 0x0f {
            break;
        }
        value |= u32::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid Minecraft VarInt",
    ))
}
