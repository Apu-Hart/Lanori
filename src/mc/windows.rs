use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::{offset_of, size_of, size_of_val};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, PathBuf, Prefix};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use winapi::shared::iprtrmib::{TCP_TABLE_OWNER_PID_LISTENER, UDP_TABLE_OWNER_PID};
use winapi::shared::minwindef::FILETIME;
use winapi::shared::tcpmib::{MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID};
use winapi::shared::udpmib::{MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID};
use winapi::shared::winerror::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use winapi::shared::ws2def::{AF_INET, AF_INET6};
use winapi::um::iphlpapi::{GetExtendedTcpTable, GetExtendedUdpTable};
use winapi::um::processthreadsapi::{GetProcessTimes, OpenProcess};
use winapi::um::shellapi::CommandLineToArgvW;
use winapi::um::winbase::{LocalFree, QueryFullProcessImageNameW};
use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;
use zeroize::{Zeroize, Zeroizing};

use super::GameTarget;
use super::scanning::Announcement;
use super::status;

#[derive(Clone, Copy)]
struct OwnedSocket {
    address: SocketAddr,
    owner: u32,
}

impl OwnedSocket {
    fn matches_sender(self, owner: u32, source: SocketAddr) -> bool {
        self.owner == owner
            && self.address.port() == source.port()
            && (self.address.is_ipv6() || source.is_ipv4())
            && (self.address.ip().is_unspecified() || self.address.ip() == source.ip())
    }

    fn game(self) -> GameTarget {
        let address = match self.address {
            SocketAddr::V4(addr) if addr.ip().is_unspecified() => {
                (Ipv4Addr::LOCALHOST, addr.port()).into()
            }
            SocketAddr::V6(mut addr) if addr.ip().is_unspecified() => {
                addr.set_ip(Ipv6Addr::LOCALHOST);
                address_v6(addr)
            }
            address => address,
        };
        GameTarget {
            address,
            owner: Some(self.owner),
        }
    }
}

fn address_v6(address: SocketAddrV6) -> SocketAddr {
    address
        .ip()
        .to_ipv4_mapped()
        .map_or(SocketAddr::V6(address), |ip| (ip, address.port()).into())
}

fn read_table(ipv6: bool, tcp: bool) -> io::Result<Vec<u32>> {
    let family = if ipv6 { AF_INET6 } else { AF_INET } as u32;
    let mut buffer = vec![0u32; 512];
    for _ in 0..3 {
        let mut size = size_of_val(&buffer[..]) as u32;
        let status = unsafe {
            if tcp {
                GetExtendedTcpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            } else {
                GetExtendedUdpTable(
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                    0,
                    family,
                    UDP_TABLE_OWNER_PID,
                    0,
                )
            }
        };
        match status {
            NO_ERROR if size as usize <= size_of_val(&buffer[..]) => {
                buffer.truncate(size as usize / size_of::<u32>());
                return Ok(buffer);
            }
            ERROR_INSUFFICIENT_BUFFER if size <= 16 * 1024 * 1024 => {
                buffer.resize((size as usize).div_ceil(size_of::<u32>()), 0);
            }
            NO_ERROR => return Err(io::ErrorKind::InvalidData.into()),
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
    }
    Err(io::Error::from_raw_os_error(
        ERROR_INSUFFICIENT_BUFFER as i32,
    ))
}

fn socket_rows(ipv6: bool, tcp: bool) -> io::Result<Vec<OwnedSocket>> {
    let word = size_of::<u32>();
    let (size, addr, scope, port, owner) = match (ipv6, tcp) {
        (false, true) => (
            size_of::<MIB_TCPROW_OWNER_PID>(),
            offset_of!(MIB_TCPROW_OWNER_PID, dwLocalAddr),
            0,
            offset_of!(MIB_TCPROW_OWNER_PID, dwLocalPort),
            offset_of!(MIB_TCPROW_OWNER_PID, dwOwningPid),
        ),
        (true, true) => (
            size_of::<MIB_TCP6ROW_OWNER_PID>(),
            offset_of!(MIB_TCP6ROW_OWNER_PID, ucLocalAddr),
            offset_of!(MIB_TCP6ROW_OWNER_PID, dwLocalScopeId),
            offset_of!(MIB_TCP6ROW_OWNER_PID, dwLocalPort),
            offset_of!(MIB_TCP6ROW_OWNER_PID, dwOwningPid),
        ),
        (false, false) => (
            size_of::<MIB_UDPROW_OWNER_PID>(),
            offset_of!(MIB_UDPROW_OWNER_PID, dwLocalAddr),
            0,
            offset_of!(MIB_UDPROW_OWNER_PID, dwLocalPort),
            offset_of!(MIB_UDPROW_OWNER_PID, dwOwningPid),
        ),
        (true, false) => (
            size_of::<MIB_UDP6ROW_OWNER_PID>(),
            offset_of!(MIB_UDP6ROW_OWNER_PID, ucLocalAddr),
            offset_of!(MIB_UDP6ROW_OWNER_PID, dwLocalScopeId),
            offset_of!(MIB_UDP6ROW_OWNER_PID, dwLocalPort),
            offset_of!(MIB_UDP6ROW_OWNER_PID, dwOwningPid),
        ),
    };
    let buffer = read_table(ipv6, tcp)?;
    let (&count, rows) = buffer.split_first().ok_or(io::ErrorKind::InvalidData)?;
    let words = size / word;
    let used = (count as usize)
        .checked_mul(words)
        .ok_or(io::ErrorKind::InvalidData)?;
    let rows = rows.get(..used).ok_or(io::ErrorKind::InvalidData)?;
    let mut sockets = Vec::with_capacity(count as usize);
    for row in rows.chunks_exact(words) {
        let port = u16::from_be(row[port / word] as u16);
        let address = if ipv6 {
            let mut ip = [0; 16];
            for (bytes, value) in ip.chunks_exact_mut(word).zip(&row[addr / word..]) {
                bytes.copy_from_slice(&value.to_ne_bytes());
            }
            address_v6(SocketAddrV6::new(ip.into(), port, 0, row[scope / word]))
        } else {
            (Ipv4Addr::from(row[addr / word].to_ne_bytes()), port).into()
        };
        sockets.push(OwnedSocket {
            address,
            owner: row[owner / word],
        });
    }
    Ok(sockets)
}

fn endpoints(tcp: bool, details: &mut BTreeSet<String>) -> Option<Vec<OwnedSocket>> {
    let kind = if tcp { "TCP listener" } else { "UDP endpoint" };
    let mut rows = None;
    for ipv6 in [false, true] {
        match socket_rows(ipv6, tcp) {
            Ok(sockets) => rows.get_or_insert_with(Vec::new).extend(sockets),
            Err(error) => {
                let family = if ipv6 { "IPv6" } else { "IPv4" };
                details.insert(format!("{family} {kind} enumeration failed: {error}"));
            }
        }
    }
    if tcp && rows.is_some() {
        details.insert("TCP listener enumeration completed".into());
    }
    rows
}

pub(crate) fn owns_lan_sender(
    game: GameTarget,
    announcements: &[Announcement],
) -> Option<Announcement> {
    let owner = game.owner?;
    if !announcements
        .iter()
        .any(|packet| packet.port == game.port())
    {
        return None;
    }
    let sockets = endpoints(false, &mut BTreeSet::new())?;
    announcements
        .iter()
        .filter(|packet| packet.port == game.port())
        .find_map(|packet| {
            sockets
                .iter()
                .any(|socket| socket.matches_sender(owner, packet.source))
                .then(|| packet.clone())
        })
}

pub(crate) fn lan_receiver_status() -> (String, Option<bool>) {
    let mut details = BTreeSet::new();
    let sockets = endpoints(false, &mut details).unwrap_or_default();
    let mut owners = HashSet::new();
    let mut recognized = HashMap::new();
    let mut ipv6_receiver = false;
    for row in sockets
        .iter()
        .filter(|row| row.address.port() == super::LAN_GROUP.port())
    {
        owners.insert(row.owner);
        let client = recognized.entry(row.owner).or_insert_with(|| {
            inspect_client(row.owner, false, &mut BTreeSet::new())
                .is_some_and(|client| client.recognized())
        });
        ipv6_receiver |= *client && row.address.is_ipv6();
    }
    let mut state = format!(
        "UDP 4445 owner count {}, recognized Minecraft processes {}",
        owners.len(),
        recognized.values().filter(|&&client| client).count(),
    );
    for error in details {
        state.push_str(&format!("; {error}"));
    }
    (state, recognized.values().any(|client| *client).then_some(ipv6_receiver))
}

pub(crate) fn listener_present(game: GameTarget) -> Option<bool> {
    let owner = game.owner?;
    // An IPv4-mapped row can belong to a dual-stack IPv6 listener
    let v4 = game
        .address
        .is_ipv4()
        .then(|| socket_rows(false, true).ok())
        .flatten();
    let v6 = socket_rows(true, true);
    let matches = |rows: &[OwnedSocket]| {
        rows.iter()
            .any(|row| row.owner == owner && row.game() == game)
    };
    if v4.as_deref().is_some_and(matches) || v6.as_deref().is_ok_and(matches) {
        Some(true)
    } else if (v6.is_ok() || v6.as_ref().err().and_then(io::Error::raw_os_error) == Some(50))
        && (game.address.is_ipv6() || v4.is_some())
    {
        Some(false)
    } else {
        None
    }
}

#[derive(Default)]
pub(crate) struct HostSearch {
    last: BTreeSet<String>,
}

impl HostSearch {
    pub(crate) fn find(
        &mut self,
        announcements: &[Announcement],
        previous: Option<GameTarget>,
    ) -> Option<GameTarget> {
        let mut details = BTreeSet::new();
        let game = find_game(announcements, previous, &mut details);
        if game.is_none() {
            details.insert("Host game detection pending".into());
        }
        for entry in details.difference(&self.last) {
            logging!("LAN", "{entry}");
        }
        self.last = details;
        game
    }
}

fn find_game(
    announcements: &[Announcement],
    previous: Option<GameTarget>,
    details: &mut BTreeSet<String>,
) -> Option<GameTarget> {
    let tcp = endpoints(true, details)?;
    let udp = if announcements.is_empty() {
        None
    } else {
        endpoints(false, details)
    };
    let allowed = |row: &OwnedSocket| {
        row.owner != 0
            && row.address.port() != 0
            && previous.is_none_or(|game| game.owner == Some(row.owner) && game != row.game())
    };
    let mut verified = Vec::new();
    let mut clients = HashMap::new();
    for packet in announcements {
        for row in tcp
            .iter()
            .filter(|row| row.address.port() == packet.port && allowed(row))
        {
            let matches_sender = udp.as_ref().is_some_and(|sockets| {
                sockets
                    .iter()
                    .any(|socket| socket.matches_sender(row.owner, packet.source))
            });
            if !matches_sender {
                details.insert(format!(
                    "Listener ownership mismatch for announced port {} and PID {}",
                    packet.port, row.owner
                ));
                continue;
            }
            let game = row.game();
            let client = clients
                .entry(row.owner)
                .or_insert_with(|| inspect_client(row.owner, true, details));
            if let Some(client) = client
                && (client.recognized() || status::is_reachable(game.address))
                && listener_present(game) == Some(true)
            {
                verified.push(game);
            }
        }
    }
    if !verified.is_empty() {
        return select_game(verified, details);
    }

    let mut checked = HashSet::new();
    for row in tcp.iter().filter(|row| allowed(row)) {
        if !checked.insert(row.owner) {
            continue;
        }
        let announced = announcements
            .iter()
            .any(|packet| packet.port == row.address.port());
        let client = clients
            .entry(row.owner)
            .or_insert_with(|| inspect_client(row.owner, announced, details));
        let Some(client) = client else { continue };
        let Some(port) = client_published_port(row.owner, client, details) else {
            continue;
        };
        let mut candidates = tcp.iter().filter(|candidate| {
            candidate.owner == row.owner && candidate.address.port() == port && allowed(candidate)
        });
        if let Some(game) = candidates.find_map(|candidate| {
            let game = candidate.game();
            (listener_present(game) == Some(true)).then_some(game)
        }) {
            verified.push(game);
        } else {
            details.insert(format!(
                "Listener ownership mismatch for published port {port} and PID {}",
                row.owner
            ));
        }
    }
    if !verified.is_empty() {
        return select_game(verified, details);
    }

    // A valid client and status reply can corroborate a local announcement without a UDP owner row
    for packet in announcements {
        for row in tcp
            .iter()
            .filter(|row| row.address.port() == packet.port && allowed(row))
        {
            let game = row.game();
            if clients
                .get(&row.owner)
                .and_then(Option::as_ref)
                .is_some_and(Client::recognized)
                && status::is_reachable(game.address)
                && listener_present(game) == Some(true)
            {
                verified.push(game);
                break;
            }
        }
    }
    select_game(verified, details)
}

fn select_game(candidates: Vec<GameTarget>, details: &mut BTreeSet<String>) -> Option<GameTarget> {
    let result = unique_game(&candidates);
    if !candidates.is_empty() && result.is_none() {
        details.insert("Multiple local Minecraft worlds match the available evidence".into());
    }
    result
}

fn unique_game(candidates: &[GameTarget]) -> Option<GameTarget> {
    let first = *candidates.first()?;
    candidates
        .iter()
        .all(|game| game.port() == first.port() && game.owner == first.owner)
        .then_some(first)
}

struct Client {
    process: OwnedHandle,
    directory: Result<PathBuf, DirectoryError>,
}

impl Client {
    fn recognized(&self) -> bool {
        matches!(
            self.directory,
            Ok(_) | Err(DirectoryError::Missing | DirectoryError::UnsupportedPath)
        )
    }
}

fn inspect_client(pid: u32, announced: bool, details: &mut BTreeSet<String>) -> Option<Client> {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        if announced {
            let error = io::Error::last_os_error();
            details.insert(format!("Cannot inspect listener process {pid}: {error}"));
        }
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle.cast()) };
    let mut image = [0u16; 1024];
    let mut len = image.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle, 0, image.as_mut_ptr(), &mut len) } == 0 {
        if announced {
            let error = io::Error::last_os_error();
            details.insert(format!("Cannot identify listener process {pid}: {error}"));
        }
        return None;
    }
    let path = PathBuf::from(OsString::from_wide(&image[..len as usize]));
    let name = path.file_name()?.to_str()?;
    if !(name.eq_ignore_ascii_case("java.exe") || name.eq_ignore_ascii_case("javaw.exe")) {
        return None;
    }
    details.insert(format!("Java process candidate found (PID {pid})"));
    let directory = client_directory(&process);
    let client = Client { process, directory };
    if client.recognized() {
        details.insert(format!("Minecraft instance recognized (PID {pid})"));
    }
    if let Err(reason) = &client.directory {
        details.insert(format!(
            "Game directory unavailable for PID {pid}: {reason}"
        ));
    }
    Some(client)
}

fn client_published_port(pid: u32, client: &Client, details: &mut BTreeSet<String>) -> Option<u16> {
    let directory = client.directory.as_ref().ok()?;
    let started = match process_start(&client.process) {
        Ok(started) => started,
        Err(error) => {
            details.insert(format!(
                "Cannot confirm the start time of Minecraft process {pid}: {error}"
            ));
            return None;
        }
    };
    match read_publication(directory, started) {
        Ok(Some(Publication::Started(port))) => {
            details.insert(format!("Published port found for PID {pid}: {port}"));
            Some(port)
        }
        Ok(Some(Publication::Stopped)) => {
            details.insert(format!(
                "The Minecraft instance for PID {pid} has stopped publishing"
            ));
            None
        }
        Ok(Some(Publication::Unsupported)) => {
            details.insert(format!(
                "Log parser rejected unsupported format or port for PID {pid}"
            ));
            None
        }
        Ok(None) => {
            details.insert(format!("No current publication entry found for PID {pid}"));
            None
        }
        Err(error) => {
            let reason = error.raw_os_error().map_or_else(
                || format!("{:?}", error.kind()),
                |code| format!("Windows error {code}"),
            );
            details.insert(format!(
                "Cannot read the Minecraft publication log for PID {pid}: {reason}"
            ));
            None
        }
    }
}

fn read_publication(
    directory: &std::path::Path,
    started: SystemTime,
) -> io::Result<Option<Publication>> {
    let mut file = File::open(directory.join("logs/latest.log"))?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.modified()? < started {
        return Ok(None);
    }
    let limit = 64 * 1024;
    let offset = meta.len().saturating_sub(limit);
    file.seek(SeekFrom::Start(offset))?;
    let mut tail = Vec::new();
    file.take(limit).read_to_end(&mut tail)?;
    let start = if offset == 0 {
        0
    } else {
        tail.iter()
            .position(|&byte| byte == b'\n')
            .map_or(tail.len(), |i| i + 1)
    };
    let end = tail
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |i| i + 1);
    let Some(records) = tail.get(start..end) else {
        return Ok(None);
    };
    Ok(records
        .rsplit(|&byte| byte == b'\n')
        .find_map(|line| parse_publication(std::str::from_utf8(line).ok()?)))
}

#[derive(Clone, Copy)]
enum Publication {
    Started(u16),
    Stopped,
    Unsupported,
}

fn bracket_field(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix('[')?.split_once(']')
}

fn publication_message(message: &str) -> Option<Publication> {
    let message = message.trim();
    if ["Stopping server", "Stopping singleplayer server"]
        .into_iter()
        .any(|prefix| {
            message
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with([' ', ':', '.']))
        })
    {
        return Some(Publication::Stopped);
    }
    let value = message.strip_prefix("Started serving on ")?;
    let parsed = if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse::<u16>().ok().filter(|&port| port != 0)
    } else {
        None
    };
    Some(parsed.map_or(Publication::Unsupported, Publication::Started))
}

fn parse_publication(line: &str) -> Option<Publication> {
    let (time, rest) = bracket_field(line.trim_start_matches('\u{feff}'))?;
    let (thread_level, tail) = bracket_field(rest.trim_start())?;
    if !matches!(thread_level, "Render thread/INFO" | "Server thread/INFO") {
        return None;
    }

    let tail = tail.trim_start();
    let parenthesized = tail.starts_with('(');
    let logger = if parenthesized {
        tail.strip_prefix('(')?.split_once(')')
    } else {
        bracket_field(tail)
    };
    let (message, valid_logger, spaced) = match logger {
        Some((category, text)) => (
            text.trim_start(),
            !category.is_empty()
                && !category.contains(['[', '('])
                && !category.chars().any(char::is_control),
            text.starts_with(char::is_whitespace),
        ),
        None => (tail, !tail.starts_with(['[', '(']), false),
    };
    let valid_time = time.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && !time.contains('[')
        && !time.chars().any(char::is_control);
    let body = message
        .strip_prefix(':')
        .or_else(|| (parenthesized && spaced).then_some(message));
    if valid_time
        && valid_logger
        && let Some(text) = body
    {
        return publication_message(text);
    }

    // Log unrecognized headers for diagnosis without trusting their message or port
    let candidate = message
        .strip_prefix(':')
        .or_else(|| tail.rsplit_once("]:").map(|(_, text)| text))
        .unwrap_or(message);
    publication_message(candidate).map(|_| Publication::Unsupported)
}

fn process_start(process: &OwnedHandle) -> io::Result<SystemTime> {
    let mut time = [FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }; 4];
    let [start, exit, kernel, user] = &mut time;
    if unsafe { GetProcessTimes(process.as_raw_handle().cast(), start, exit, kernel, user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let ticks = (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime);
    ticks
        .checked_sub(116_444_736_000_000_000)
        .and_then(|ticks| ticks.checked_mul(100))
        .and_then(|nanos| UNIX_EPOCH.checked_add(Duration::from_nanos(nanos)))
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    capacity: u16,
    buffer: *const u16,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: *mut c_void,
        class: u32,
        buffer: *mut c_void,
        length: u32,
        used: *mut u32,
    ) -> i32;
}

enum DirectoryError {
    CommandLineStatus(i32),
    InvalidCommandLine,
    Argv(io::Error),
    UnknownClient,
    Missing,
    UnsupportedPath,
}

impl std::fmt::Display for DirectoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CommandLineStatus(status) => write!(
                f,
                "command-line query returned NTSTATUS 0x{:08X}",
                *status as u32
            ),
            Self::InvalidCommandLine => f.write_str("invalid Windows command-line buffer"),
            Self::Argv(error) => write!(f, "cannot decode the Windows arguments: {error}"),
            Self::UnknownClient => f.write_str("Minecraft client entry point not recognized"),
            Self::Missing => f.write_str("the launcher did not pass a game directory"),
            Self::UnsupportedPath => {
                f.write_str("the launcher did not provide an absolute local drive path")
            }
        }
    }
}

fn client_directory(process: &OwnedHandle) -> Result<PathBuf, DirectoryError> {
    let mut needed = 0;
    let handle = process.as_raw_handle();
    const PROCESS_COMMAND_LINE_INFORMATION: u32 = 60;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_COMMAND_LINE_INFORMATION,
            std::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if !(size_of::<UnicodeString>() as u32..=128 * 1024).contains(&needed) {
        return Err(if status < 0 && needed == 0 {
            DirectoryError::CommandLineStatus(status)
        } else {
            DirectoryError::InvalidCommandLine
        });
    }
    let mut buffer = Zeroizing::new(vec![0usize; (needed as usize).div_ceil(size_of::<usize>())]);
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            PROCESS_COMMAND_LINE_INFORMATION,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    if status < 0 {
        return Err(DirectoryError::CommandLineStatus(status));
    }
    let info = unsafe { &*buffer.as_ptr().cast::<UnicodeString>() };
    let len = usize::from(info.length);
    let start = info
        .buffer
        .addr()
        .checked_sub(buffer.as_ptr().addr())
        .ok_or(DirectoryError::InvalidCommandLine)?;
    if len == 0
        || len % 2 != 0
        || start % 2 != 0
        || start
            .checked_add(len)
            .is_none_or(|end| end > size_of_val(&buffer[..]))
    {
        return Err(DirectoryError::InvalidCommandLine);
    }
    let mut line = Zeroizing::new(Vec::with_capacity(len / 2 + 1));
    line.extend_from_slice(unsafe { std::slice::from_raw_parts(info.buffer, len / 2) });
    line.push(0);
    let mut count = 0;
    let args = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
    if args.is_null() {
        return Err(DirectoryError::Argv(io::Error::last_os_error()));
    }
    let argc = usize::try_from(count).unwrap_or_default();
    let argv = unsafe { std::slice::from_raw_parts(args, argc) };
    let directory = minecraft_directory(argv);
    for &arg in argv {
        let length = unsafe { wide_arg(arg) }.len();
        unsafe { std::slice::from_raw_parts_mut(arg, length) }.zeroize();
    }
    unsafe { LocalFree(args.cast()) };
    directory
}

fn minecraft_directory(argv: &[*mut u16]) -> Result<PathBuf, DirectoryError> {
    let mut main = false;
    let mut forge = false;
    let mut client_target = false;
    let mut directory = None;
    for (index, &arg) in argv.iter().enumerate() {
        let arg = unsafe { wide_arg(arg) };
        let matches = |flag: &str| arg.iter().copied().eq(flag.encode_utf16());
        let next = argv.get(index + 1).copied();
        if [
            "net.minecraft.client.main.Main",
            "net.fabricmc.loader.impl.launch.knot.KnotClient",
            "net.fabricmc.loader.launch.knot.KnotClient",
            "org.quiltmc.loader.impl.launch.knot.KnotClient",
        ]
        .into_iter()
        .any(matches)
        {
            main = true;
        } else if matches("cpw.mods.bootstraplauncher.BootstrapLauncher")
            || matches("cpw.mods.modlauncher.Launcher")
        {
            forge = true;
        } else if let Some(value) = option_value(arg, "--launchTarget", next) {
            client_target = [
                "forgeclient",
                "forge_client",
                "neoforgeclient",
                "neoforge_client",
            ]
            .into_iter()
            .any(|flag| value.iter().copied().eq(flag.encode_utf16()));
        } else if let Some(value) = option_value(arg, "--gameDir", next) {
            directory = Some(PathBuf::from(OsString::from_wide(value)));
        }
    }

    if !(main || forge && client_target) {
        return Err(DirectoryError::UnknownClient);
    }
    let path = directory
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or(DirectoryError::Missing)?;
    if path.is_absolute()
        && matches!(path.components().next(),
        Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        Ok(path)
    } else {
        Err(DirectoryError::UnsupportedPath)
    }
}

fn option_value<'a>(argument: &'a [u16], flag: &str, next: Option<*mut u16>) -> Option<&'a [u16]> {
    let (prefix, rest) = argument.split_at_checked(flag.len())?;
    if !prefix.iter().copied().eq(flag.encode_utf16()) {
        return None;
    }
    match rest {
        [] => next.map(|value| unsafe { wide_arg(value) }),
        [equals, value @ ..] if *equals == u16::from(b'=') => Some(value),
        _ => None,
    }
}

unsafe fn wide_arg<'a>(arg: *const u16) -> &'a [u16] {
    let len = (0..)
        .take_while(|&index| unsafe { *arg.add(index) } != 0)
        .count();
    unsafe { std::slice::from_raw_parts(arg, len) }
}
