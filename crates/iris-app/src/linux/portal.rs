//! Minimal D-Bus client for the XDG Desktop Portal `FileChooser.OpenFile` method.
//!
//! Implemented directly over the session-bus Unix socket (no zbus/ashpd dependency):
//! EXTERNAL authentication, method calls, `Request.Response` signals, and the small subset of
//! D-Bus values needed for `ssa{sv}` / `ua{sv}`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const ENDIAN_LE: u8 = b'l';
const ENDIAN_BE: u8 = b'B';
const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;

const BUS_NAME: &str = "org.freedesktop.DBus";
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PENDING_MESSAGES: usize = 64;

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Show the desktop file picker and return the selected path, or `Ok(None)` if cancelled.
///
/// This blocks until the user chooses a file, so callers must run it on a worker thread.
pub fn open_file_dialog() -> Result<Option<PathBuf>, String> {
    let mut bus = Bus::connect()?;
    bus.hello()?;
    bus.add_match(&format!(
        "type='signal',sender='{BUS_NAME}',interface='{BUS_NAME}',\
         member='NameOwnerChanged',arg0='{PORTAL_NAME}'"
    ))?;
    let portal = bus.portal_owner()?;
    bus.add_match(&format!(
        "type='signal',sender='{portal}',interface='{REQUEST_INTERFACE}',member='Response'"
    ))?;
    let token = format!(
        "iris_open_{}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
        TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let handle = bus.open_file(&portal, &token)?;
    let message = bus.wait_response(&portal, &handle)?;
    let (response, uris) = parse_response_body(&message.body, message.le)?;
    picked_path(response, &uris)
}

fn picked_path(response: u32, uris: &[String]) -> Result<Option<PathBuf>, String> {
    match response {
        0 => {}
        1 => return Ok(None),
        code => return Err(format!("file picker ended with response {code}")),
    }
    let uri = uris
        .first()
        .ok_or_else(|| "file picker returned no file".to_string())?;
    let path = super::wayland::parse_first_file_uri(uri)
        .ok_or_else(|| "file picker returned an unsupported URI".to_string())?;
    Ok(Some(path))
}

struct Bus {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    serial: u32,
    pending: VecDeque<Message>,
}

struct Message {
    le: bool,
    msg_type: u8,
    reply_serial: Option<u32>,
    /// Unique name of the sending connection, filled in by the bus so it cannot be forged.
    sender: Option<String>,
    path: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    body: Vec<u8>,
}

impl Message {
    fn is_signal(&self, sender: &str, interface: &str, member: &str) -> bool {
        self.msg_type == MSG_SIGNAL
            && self.sender.as_deref() == Some(sender)
            && self.interface.as_deref() == Some(interface)
            && self.member.as_deref() == Some(member)
    }
}

impl Bus {
    fn connect() -> Result<Self, String> {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .unwrap_or_else(|_| "unix:runtime=yes".to_string());
        let stream = connect_address(&address)?;
        let mut writer = stream
            .try_clone()
            .map_err(|e| format!("clone D-Bus socket: {e}"))?;
        let mut reader = BufReader::new(stream);
        authenticate(&mut reader, &mut writer)?;
        Ok(Self {
            reader,
            writer,
            serial: 1,
            pending: VecDeque::new(),
        })
    }

    fn next_serial(&mut self) -> u32 {
        let serial = self.serial;
        self.serial = self.serial.wrapping_add(1).max(1);
        serial
    }

    fn hello(&mut self) -> Result<(), String> {
        self.call_bus("Hello", None, &[])?;
        Ok(())
    }

    fn add_match(&mut self, rule: &str) -> Result<(), String> {
        let mut body = Vec::new();
        push_string(&mut body, rule)?;
        self.call_bus("AddMatch", Some("s"), &body)?;
        Ok(())
    }

    /// Unique bus name of the running portal, starting it first if needed.
    fn portal_owner(&mut self) -> Result<String, String> {
        let mut name = Vec::new();
        push_string(&mut name, PORTAL_NAME)?;
        let mut start = name.clone();
        align_vec(&mut start, 4);
        push_u32_raw(&mut start, 0);
        // Fails for a running portal that has no service file, so only the owner lookup decides.
        let _ = self.call_bus("StartServiceByName", Some("su"), &start);
        let reply = self.call_bus("GetNameOwner", Some("s"), &name)?;
        Cursor::new(&reply.body, reply.le)
            .read_string()
            .map_err(|e| format!("invalid GetNameOwner reply: {e}"))
    }

    fn open_file(&mut self, portal: &str, token: &str) -> Result<String, String> {
        let body = encode_open_file_body(token)?;
        // Owner changes seen so far belong to the portal starting up.
        self.pending.clear();
        let reply = self.call(
            portal,
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.FileChooser",
            "OpenFile",
            Some("ssa{sv}"),
            &body,
        )?;
        let mut cur = Cursor::new(&reply.body, reply.le);
        cur.read_string()
            .map_err(|e| format!("invalid OpenFile reply: {e}"))
    }

    fn call_bus(
        &mut self,
        member: &str,
        signature: Option<&str>,
        body: &[u8],
    ) -> Result<Message, String> {
        self.call(
            BUS_NAME,
            "/org/freedesktop/DBus",
            BUS_NAME,
            member,
            signature,
            body,
        )
    }

    /// `destination` must be a unique name or the bus itself: only its own replies are accepted.
    fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: Option<&str>,
        body: &[u8],
    ) -> Result<Message, String> {
        let serial = self.next_serial();
        let mut fields = vec![
            (FIELD_PATH, FieldValue::ObjectPath(path)),
            (FIELD_INTERFACE, FieldValue::String(interface)),
            (FIELD_MEMBER, FieldValue::String(member)),
            (FIELD_DESTINATION, FieldValue::String(destination)),
        ];
        if let Some(signature) = signature {
            fields.push((FIELD_SIGNATURE, FieldValue::Signature(signature)));
        }
        let bytes = encode_method_call(serial, &fields, body)?;
        self.writer
            .write_all(&bytes)
            .and_then(|_| self.writer.flush())
            .map_err(|e| format!("write D-Bus method call: {e}"))?;

        loop {
            let message = self.read_message()?;
            let from_bus = message.sender.as_deref() == Some(BUS_NAME);
            let from_destination = message.sender.as_deref() == Some(destination);
            if message.reply_serial == Some(serial) {
                match message.msg_type {
                    MSG_METHOD_RETURN if from_destination => return Ok(message),
                    MSG_ERROR if from_destination || from_bus => {
                        return Err(format_bus_error(&message));
                    }
                    _ => {}
                }
            }
            if message.msg_type == MSG_SIGNAL && (from_destination || from_bus) {
                self.stash(message)?;
            }
        }
    }

    fn wait_response(&mut self, portal: &str, handle: &str) -> Result<Message, String> {
        loop {
            let message = match self.pending.pop_front() {
                Some(message) => message,
                None => self.read_message()?,
            };
            if message.is_signal(portal, REQUEST_INTERFACE, "Response")
                && message.path.as_deref() == Some(handle)
            {
                return Ok(message);
            }
            if message.is_signal(BUS_NAME, BUS_NAME, "NameOwnerChanged") {
                return Err("the desktop portal stopped while the picker was open".to_string());
            }
        }
    }

    fn stash(&mut self, message: Message) -> Result<(), String> {
        if self.pending.len() >= MAX_PENDING_MESSAGES {
            return Err("unexpected D-Bus traffic while waiting for portal".to_string());
        }
        self.pending.push_back(message);
        Ok(())
    }

    fn read_message(&mut self) -> Result<Message, String> {
        let mut fixed = [0u8; 16];
        self.reader
            .read_exact(&mut fixed)
            .map_err(|e| format!("read D-Bus header: {e}"))?;
        let le = match fixed[0] {
            ENDIAN_LE => true,
            ENDIAN_BE => false,
            other => return Err(format!("invalid D-Bus endianness byte: {other}")),
        };
        let msg_type = fixed[1];
        let body_len = read_u32_bytes(&fixed[4..8], le) as usize;
        let fields_len = read_u32_bytes(&fixed[12..16], le) as usize;
        if body_len > MAX_MESSAGE_BYTES || fields_len > MAX_MESSAGE_BYTES {
            return Err("D-Bus message exceeds size limit".to_string());
        }

        let mut fields_bytes = vec![0u8; fields_len];
        self.reader
            .read_exact(&mut fields_bytes)
            .map_err(|e| format!("read D-Bus fields: {e}"))?;
        let pad = (8 - ((16 + fields_len) % 8)) % 8;
        if pad > 0 {
            let mut padding = [0u8; 8];
            self.reader
                .read_exact(&mut padding[..pad])
                .map_err(|e| format!("read D-Bus padding: {e}"))?;
        }
        let mut body = vec![0u8; body_len];
        self.reader
            .read_exact(&mut body)
            .map_err(|e| format!("read D-Bus body: {e}"))?;

        let fields = parse_header_fields(&fields_bytes, le)?;
        Ok(Message {
            le,
            msg_type,
            reply_serial: fields.reply_serial,
            sender: fields.sender,
            path: fields.path,
            interface: fields.interface,
            member: fields.member,
            error_name: fields.error_name,
            body,
        })
    }
}

fn authenticate(reader: &mut BufReader<UnixStream>, writer: &mut UnixStream) -> Result<(), String> {
    let uid = rustix::process::getuid().as_raw().to_string();
    let mut hex_uid = String::with_capacity(uid.len() * 2);
    for byte in uid.bytes() {
        use std::fmt::Write as _;
        let _ = write!(hex_uid, "{byte:02x}");
    }
    writer
        .write_all(b"\0")
        .and_then(|_| writer.write_all(format!("AUTH EXTERNAL {hex_uid}\r\n").as_bytes()))
        .and_then(|_| writer.flush())
        .map_err(|e| format!("D-Bus authentication write failed: {e}"))?;

    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .map_err(|e| format!("D-Bus authentication read failed: {e}"))?;
    if !line.starts_with(b"OK ") {
        return Err(format!(
            "D-Bus authentication failed: {}",
            String::from_utf8_lossy(&line).trim()
        ));
    }
    writer
        .write_all(b"BEGIN\r\n")
        .and_then(|_| writer.flush())
        .map_err(|e| format!("D-Bus authentication handshake failed: {e}"))?;
    Ok(())
}

fn connect_address(address: &str) -> Result<UnixStream, String> {
    let mut last_error = "no usable unix D-Bus address".to_string();
    for candidate in address.split(';') {
        let Some(params) = candidate.strip_prefix("unix:") else {
            continue;
        };
        let mut path: Option<Vec<u8>> = None;
        let mut abstract_name: Option<Vec<u8>> = None;
        for kv in params.split(',') {
            if let Some(value) = kv.strip_prefix("path=") {
                path = Some(super::wayland::percent_decode(value));
            } else if let Some(value) = kv.strip_prefix("abstract=") {
                abstract_name = Some(super::wayland::percent_decode(value));
            } else if kv == "runtime=yes"
                && let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
            {
                let mut bus_path = PathBuf::from(dir);
                bus_path.push("bus");
                path = Some(bus_path.into_os_string().into_vec());
            }
        }
        if let Some(bytes) = path {
            let path = PathBuf::from(OsString::from_vec(bytes));
            match UnixStream::connect(&path) {
                Ok(stream) => return Ok(stream),
                Err(err) => last_error = format!("connect {}: {err}", path.display()),
            }
        }
        if let Some(bytes) = abstract_name {
            match SocketAddr::from_abstract_name(&bytes) {
                Ok(addr) => match UnixStream::connect_addr(&addr) {
                    Ok(stream) => return Ok(stream),
                    Err(err) => last_error = format!("connect abstract socket: {err}"),
                },
                Err(err) => last_error = format!("invalid abstract socket address: {err}"),
            }
        }
    }
    Err(last_error)
}

#[derive(Copy, Clone)]
enum FieldValue<'a> {
    ObjectPath(&'a str),
    String(&'a str),
    Signature(&'a str),
}

fn encode_method_call(
    serial: u32,
    fields: &[(u8, FieldValue<'_>)],
    body: &[u8],
) -> Result<Vec<u8>, String> {
    let header_fields = encode_header_fields(fields)?;
    let body_len = u32::try_from(body.len()).map_err(|_| "D-Bus body too large".to_string())?;
    let fields_len =
        u32::try_from(header_fields.len()).map_err(|_| "D-Bus header too large".to_string())?;
    let mut out = Vec::with_capacity(16 + header_fields.len() + 8 + body.len());
    out.push(ENDIAN_LE);
    out.push(MSG_METHOD_CALL);
    out.push(0);
    out.push(1);
    out.extend_from_slice(&body_len.to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&fields_len.to_le_bytes());
    out.extend_from_slice(&header_fields);
    align_vec(&mut out, 8);
    out.extend_from_slice(body);
    Ok(out)
}

fn encode_header_fields(fields: &[(u8, FieldValue<'_>)]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for (code, value) in fields {
        align_vec(&mut out, 8);
        out.push(*code);
        match value {
            FieldValue::ObjectPath(path) => {
                push_signature(&mut out, "o")?;
                push_string(&mut out, path)?;
            }
            FieldValue::String(text) => {
                push_signature(&mut out, "s")?;
                push_string(&mut out, text)?;
            }
            FieldValue::Signature(signature) => {
                push_signature(&mut out, "g")?;
                push_signature(&mut out, signature)?;
            }
        }
    }
    Ok(out)
}

fn encode_open_file_body(token: &str) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    push_string(&mut body, "")?;
    push_string(&mut body, "Open Image")?;

    // a{sv} with {"handle_token": <token>}
    align_vec(&mut body, 4);
    let array_len_pos = body.len();
    push_u32_raw(&mut body, 0);
    align_vec(&mut body, 8);
    let entries_start = body.len();
    push_string(&mut body, "handle_token")?;
    push_signature(&mut body, "s")?;
    align_vec(&mut body, 4);
    push_string(&mut body, token)?;
    let array_len = u32::try_from(body.len() - entries_start)
        .map_err(|_| "D-Bus options array too large".to_string())?;
    body[array_len_pos..array_len_pos + 4].copy_from_slice(&array_len.to_le_bytes());
    Ok(body)
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
    le: bool,
}

struct ParsedFields {
    path: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    error_name: Option<String>,
    sender: Option<String>,
    reply_serial: Option<u32>,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8], le: bool) -> Self {
        Self { data, pos: 0, le }
    }

    fn align(&mut self, alignment: usize) -> Result<(), String> {
        let rem = self.pos % alignment;
        if rem != 0 {
            let pad = alignment - rem;
            self.skip(pad)?;
        }
        Ok(())
    }

    fn skip(&mut self, len: usize) -> Result<(), String> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| "truncated D-Bus value".to_string())?;
        self.pos = end;
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let value = *self
            .data
            .get(self.pos)
            .ok_or_else(|| "truncated D-Bus byte".to_string())?;
        self.pos += 1;
        Ok(value)
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        self.align(4)?;
        let bytes = self
            .data
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| "truncated D-Bus u32".to_string())?;
        self.pos += 4;
        Ok(read_u32_bytes(bytes, self.le))
    }

    fn read_string(&mut self) -> Result<String, String> {
        self.align(4)?;
        let len = self.read_u32()? as usize;
        let bytes = self
            .data
            .get(self.pos..self.pos + len)
            .ok_or_else(|| "truncated D-Bus string".to_string())?;
        self.pos += len;
        if self.read_u8()? != 0 {
            return Err("D-Bus string missing NUL terminator".to_string());
        }
        String::from_utf8(bytes.to_vec()).map_err(|_| "D-Bus string is not UTF-8".to_string())
    }

    fn read_signature(&mut self) -> Result<String, String> {
        let len = usize::from(self.read_u8()?);
        let bytes = self
            .data
            .get(self.pos..self.pos + len)
            .ok_or_else(|| "truncated D-Bus signature".to_string())?;
        self.pos += len;
        if self.read_u8()? != 0 {
            return Err("D-Bus signature missing NUL terminator".to_string());
        }
        String::from_utf8(bytes.to_vec()).map_err(|_| "D-Bus signature is not UTF-8".to_string())
    }

    fn skip_value(&mut self, signature: &str) -> Result<(), String> {
        let bytes = signature.as_bytes();
        let first = *bytes
            .first()
            .ok_or_else(|| "empty D-Bus type signature".to_string())?;
        match first {
            b'y' => self.skip(1),
            b'b' | b'i' | b'u' | b'h' => {
                self.align(4)?;
                self.skip(4)
            }
            b'n' | b'q' => {
                self.align(2)?;
                self.skip(2)
            }
            b'x' | b't' | b'd' => {
                self.align(8)?;
                self.skip(8)
            }
            b's' | b'o' => self.read_string().map(|_| ()),
            b'g' => self.read_signature().map(|_| ()),
            b'v' => {
                let inner = self.read_signature()?;
                self.skip_value(&inner)
            }
            b'a' => {
                let elem = &signature[1..];
                self.align(4)?;
                let len = self.read_u32()? as usize;
                self.align(signature_alignment(elem)?)?;
                self.skip(len)
            }
            b'(' | b'{' => {
                let close = if first == b'(' { b')' } else { b'}' };
                if bytes.last() != Some(&close) {
                    return Err("malformed D-Bus container signature".to_string());
                }
                self.align(8)?;
                let mut rest = &signature[1..signature.len() - 1];
                while !rest.is_empty() {
                    let (one, remaining) = take_single_type(rest)?;
                    self.skip_value(one)?;
                    rest = remaining;
                }
                Ok(())
            }
            _ => Err(format!("unsupported D-Bus type: {signature}")),
        }
    }
}

fn signature_alignment(signature: &str) -> Result<usize, String> {
    match signature.as_bytes().first() {
        Some(b'y' | b'g' | b'v') => Ok(1),
        Some(b'n' | b'q') => Ok(2),
        Some(b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a') => Ok(4),
        Some(b'x' | b't' | b'd' | b'(' | b'{') => Ok(8),
        _ => Err(format!("unsupported D-Bus type: {signature}")),
    }
}

fn take_single_type(signature: &str) -> Result<(&str, &str), String> {
    let end = type_end(signature.as_bytes(), 0)?;
    Ok((&signature[..end], &signature[end..]))
}

fn type_end(bytes: &[u8], start: usize) -> Result<usize, String> {
    let first = *bytes
        .get(start)
        .ok_or_else(|| "truncated D-Bus signature".to_string())?;
    match first {
        b'a' => type_end(bytes, start + 1),
        b'(' | b'{' => {
            let close = if first == b'(' { b')' } else { b'}' };
            let mut i = start + 1;
            while bytes.get(i) != Some(&close) {
                i = type_end(bytes, i)?;
                if i > bytes.len() {
                    return Err("malformed D-Bus signature".to_string());
                }
            }
            Ok(i + 1)
        }
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
        | b'h' | b'v' => Ok(start + 1),
        _ => Err(format!("unsupported D-Bus type byte: {first}")),
    }
}

fn parse_header_fields(data: &[u8], le: bool) -> Result<ParsedFields, String> {
    let mut cur = Cursor::new(data, le);
    let mut fields = ParsedFields {
        path: None,
        interface: None,
        member: None,
        error_name: None,
        sender: None,
        reply_serial: None,
    };
    while cur.pos < data.len() {
        cur.align(8)?;
        if cur.pos >= data.len() {
            break;
        }
        let code = cur.read_u8()?;
        let signature = cur.read_signature()?;
        match signature.as_str() {
            "o" => {
                let value = cur.read_string()?;
                if code == FIELD_PATH {
                    fields.path = Some(value);
                }
            }
            "s" => {
                let value = cur.read_string()?;
                match code {
                    FIELD_INTERFACE => fields.interface = Some(value),
                    FIELD_MEMBER => fields.member = Some(value),
                    FIELD_ERROR_NAME => fields.error_name = Some(value),
                    FIELD_SENDER => fields.sender = Some(value),
                    _ => {}
                }
            }
            "u" => {
                let value = cur.read_u32()?;
                if code == FIELD_REPLY_SERIAL {
                    fields.reply_serial = Some(value);
                }
            }
            "g" => {
                let _ = cur.read_signature()?;
            }
            _ => cur.skip_value(&signature)?,
        }
    }
    Ok(fields)
}

fn parse_response_body(body: &[u8], le: bool) -> Result<(u32, Vec<String>), String> {
    let mut cur = Cursor::new(body, le);
    let response = cur.read_u32()?;
    cur.align(4)?;
    let array_len = cur.read_u32()? as usize;
    cur.align(8)?;
    let end = cur
        .pos
        .checked_add(array_len)
        .filter(|end| *end <= cur.data.len())
        .ok_or_else(|| "truncated portal response dictionary".to_string())?;
    let mut uris = Vec::new();
    while cur.pos < end {
        cur.align(8)?;
        if cur.pos >= end {
            break;
        }
        let key = cur.read_string()?;
        let signature = cur.read_signature()?;
        if key == "uris" && signature == "as" {
            uris = read_string_array(&mut cur)?;
        } else {
            cur.skip_value(&signature)?;
        }
        if cur.pos > end {
            return Err("malformed portal response dictionary".to_string());
        }
    }
    Ok((response, uris))
}

fn read_string_array(cur: &mut Cursor<'_>) -> Result<Vec<String>, String> {
    cur.align(4)?;
    let len = cur.read_u32()? as usize;
    cur.align(4)?;
    let end = cur
        .pos
        .checked_add(len)
        .filter(|end| *end <= cur.data.len())
        .ok_or_else(|| "truncated D-Bus string array".to_string())?;
    let mut values = Vec::new();
    while cur.pos < end {
        values.push(cur.read_string()?);
    }
    if cur.pos != end {
        return Err("malformed D-Bus string array".to_string());
    }
    Ok(values)
}

fn read_u32_bytes(bytes: &[u8], le: bool) -> u32 {
    let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if le {
        u32::from_le_bytes(arr)
    } else {
        u32::from_be_bytes(arr)
    }
}

fn align_vec(buf: &mut Vec<u8>, alignment: usize) {
    while !buf.len().is_multiple_of(alignment) {
        buf.push(0);
    }
}

fn push_u32_raw(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_string(buf: &mut Vec<u8>, value: &str) -> Result<(), String> {
    align_vec(buf, 4);
    let len = u32::try_from(value.len()).map_err(|_| "D-Bus string too large".to_string())?;
    push_u32_raw(buf, len);
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
    Ok(())
}

fn push_signature(buf: &mut Vec<u8>, signature: &str) -> Result<(), String> {
    let len = u8::try_from(signature.len()).map_err(|_| "D-Bus signature too long".to_string())?;
    buf.push(len);
    buf.extend_from_slice(signature.as_bytes());
    buf.push(0);
    Ok(())
}

fn format_bus_error(message: &Message) -> String {
    let name = message
        .error_name
        .clone()
        .unwrap_or_else(|| "org.freedesktop.DBus.Error.Failed".to_string());
    let mut cur = Cursor::new(&message.body, message.le);
    match cur.read_string() {
        Ok(text) if !text.is_empty() => format!("{name}: {text}"),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_string_array(buf: &mut Vec<u8>, values: &[&str]) -> Result<(), String> {
        align_vec(buf, 4);
        let len_pos = buf.len();
        push_u32_raw(buf, 0);
        align_vec(buf, 4);
        let start = buf.len();
        for value in values {
            push_string(buf, value)?;
        }
        let len = u32::try_from(buf.len() - start).map_err(|_| "array too large".to_string())?;
        buf[len_pos..len_pos + 4].copy_from_slice(&len.to_le_bytes());
        Ok(())
    }

    #[test]
    fn parses_portal_response_with_uris_and_unknown_variants() {
        let mut body = Vec::new();
        push_u32_raw(&mut body, 0); // success
        // a{sv}
        align_vec(&mut body, 4);
        let dict_len_pos = body.len();
        push_u32_raw(&mut body, 0);
        align_vec(&mut body, 8);
        let dict_start = body.len();

        align_vec(&mut body, 8);
        push_string(&mut body, "choices").unwrap();
        push_signature(&mut body, "as").unwrap();
        align_vec(&mut body, 4);
        push_string_array(&mut body, &["a", "b"]).unwrap();

        align_vec(&mut body, 8);
        push_string(&mut body, "uris").unwrap();
        push_signature(&mut body, "as").unwrap();
        align_vec(&mut body, 4);
        push_string_array(&mut body, &["file:///tmp/My%20Image.jpg"]).unwrap();

        let dict_len = u32::try_from(body.len() - dict_start).unwrap();
        body[dict_len_pos..dict_len_pos + 4].copy_from_slice(&dict_len.to_le_bytes());

        let (response, uris) = parse_response_body(&body, true).unwrap();
        assert_eq!(response, 0);
        assert_eq!(uris, vec!["file:///tmp/My%20Image.jpg"]);
        assert_eq!(
            super::super::wayland::parse_first_file_uri(&uris[0]),
            Some(PathBuf::from("/tmp/My Image.jpg"))
        );
    }

    const PORTAL: &str = ":1.5";
    const STRANGER: &str = ":1.9";

    fn message(msg_type: u8, sender: &str, fields: &[(u8, FieldValue<'_>)]) -> Vec<u8> {
        let mut all = vec![(FIELD_SENDER, FieldValue::String(sender))];
        all.extend_from_slice(fields);
        let mut bytes = encode_method_call(1, &all, &[]).unwrap();
        bytes[1] = msg_type;
        bytes
    }

    fn signal(sender: &str, path: &str, interface: &str, member: &str) -> Vec<u8> {
        message(
            MSG_SIGNAL,
            sender,
            &[
                (FIELD_PATH, FieldValue::ObjectPath(path)),
                (FIELD_INTERFACE, FieldValue::String(interface)),
                (FIELD_MEMBER, FieldValue::String(member)),
            ],
        )
    }

    fn owner_changed(sender: &str) -> Vec<u8> {
        signal(
            sender,
            "/org/freedesktop/DBus",
            BUS_NAME,
            "NameOwnerChanged",
        )
    }

    fn bus_receiving(incoming: &[Vec<u8>]) -> (Bus, UnixStream) {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        for bytes in incoming {
            theirs.write_all(bytes).unwrap();
        }
        let bus = Bus {
            writer: ours.try_clone().unwrap(),
            reader: BufReader::new(ours),
            serial: 1,
            pending: VecDeque::new(),
        };
        (bus, theirs)
    }

    fn wait_for_response(incoming: &[Vec<u8>]) -> Result<Message, String> {
        let (mut bus, theirs) = bus_receiving(incoming);
        drop(theirs);
        bus.wait_response(PORTAL, "/request/1")
    }

    #[test]
    fn waiting_ends_when_the_portal_goes_away() {
        let response = signal(PORTAL, "/request/1", REQUEST_INTERFACE, "Response");
        let other = signal(PORTAL, "/request/2", REQUEST_INTERFACE, "Response");
        assert!(wait_for_response(&[other.clone(), response]).is_ok());
        let err = wait_for_response(&[other, owner_changed(BUS_NAME)])
            .err()
            .unwrap();
        assert!(err.contains("portal stopped"), "{err}");
    }

    #[test]
    fn signals_from_other_programs_are_ignored() {
        let forged = signal(STRANGER, "/request/1", REQUEST_INTERFACE, "Response");
        let real = signal(PORTAL, "/request/1", REQUEST_INTERFACE, "Response");
        let mut incoming = vec![owner_changed(STRANGER)];
        incoming.extend(vec![forged; MAX_PENDING_MESSAGES * 2]);
        incoming.push(real);
        let message = wait_for_response(&incoming).unwrap();
        assert_eq!(message.sender.as_deref(), Some(PORTAL));
    }

    #[test]
    fn replies_from_other_programs_are_ignored() {
        fn reply(msg_type: u8, sender: &str) -> Vec<u8> {
            let mut bytes = message(msg_type, sender, &[]);
            let fields_len = bytes.len() - 16;
            bytes.extend([FIELD_REPLY_SERIAL, 1, b'u', 0, 1, 0, 0, 0]);
            let total = u32::try_from(fields_len + 8).unwrap();
            bytes[12..16].copy_from_slice(&total.to_le_bytes());
            bytes
        }
        let call = |incoming: &[Vec<u8>]| {
            let (mut bus, _theirs) = bus_receiving(incoming);
            bus.call(PORTAL, "/x", "a.b", "OpenFile", None, &[])
        };
        let forged = reply(MSG_METHOD_RETURN, STRANGER);
        let forged_error = reply(MSG_ERROR, STRANGER);
        let real = reply(MSG_METHOD_RETURN, PORTAL);
        let message = call(&[forged, forged_error, real]).unwrap();
        assert_eq!(message.sender.as_deref(), Some(PORTAL));
        assert!(call(&[reply(MSG_ERROR, BUS_NAME)]).is_err());
    }

    #[test]
    fn only_response_one_counts_as_a_cancel() {
        let uris = ["file:///tmp/a.jpg".to_string()];
        assert_eq!(picked_path(0, &uris), Ok(Some(PathBuf::from("/tmp/a.jpg"))));
        assert_eq!(picked_path(1, &[]), Ok(None));
        assert!(picked_path(2, &[]).is_err());
        assert!(picked_path(0, &[]).is_err());
    }

    #[test]
    fn open_file_body_uses_unpadded_array_length() {
        let body = encode_open_file_body("iris_open_test").unwrap();
        // parent_window "" -> 5 bytes, pad 3, "Open Image" -> 15 bytes, pad 1, array length
        // starts at offset 24; dict entries align to offset 32 so padding after the length is
        // not counted in the array byte length.
        assert_eq!(&body[..4], &[0, 0, 0, 0]);
        assert_eq!(body[4], 0); // NUL terminator of ""
        let array_len_pos = 24;
        let array_len =
            u32::from_le_bytes(body[array_len_pos..array_len_pos + 4].try_into().unwrap());
        let entries_start = 32;
        assert_eq!(body.len() - entries_start, array_len as usize);
    }

    #[test]
    #[ignore = "requires a live D-Bus session bus"]
    fn session_bus_get_id_smoke() {
        let mut bus = Bus::connect().expect("connect to session bus");
        bus.hello().expect("Hello");
        bus.add_match("type='signal',interface='org.freedesktop.portal.Request',member='Response'")
            .expect("AddMatch");
        let reply = bus.call_bus("GetId", None, &[]).expect("GetId");
        let mut cur = Cursor::new(&reply.body, reply.le);
        let id = cur.read_string().expect("GetId reply string");
        assert!(!id.is_empty());
    }
}
