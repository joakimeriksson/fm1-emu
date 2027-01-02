use super::*;

const DEVICE_DESC: [u8; 18] = [
    0x12, 0x01, 0x00, 0x02, 0xFF, 0x00, 0x00, 0x40, 0x00, 0x00, 0xFF, 0xFF, 0x00, 0x01, 0x00,
    0x01, 0x00, 0x01,
];

const CONFIG_DESC: [u8; 32] = [
    0x09, 0x02, 0x20, 0x00, 0x01, 0x01, 0x00, 0x80, 0x32, // configuration
    0x09, 0x04, 0x00, 0x00, 0x02, 0xFF, 0x00, 0x00, 0x00, // interface
    0x07, 0x05, 0x81, 0x02, 0x40, 0x00, 0x00, // EP 1 IN
    0x07, 0x05, 0x02, 0x02, 0x40, 0x00, 0x00, // EP 2 OUT
];

const PRODUCT: &str = "FM1 loopback";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SetupState {
    Idle,
    GetDescriptor { dtype: u8, idx: u8, len: u16 },
    SetAddress(u8),
    SetConfiguration(u8),
    GetConfiguration,
    GetStatus,
}

/// Vendor-class device with a bulk IN/OUT pair that echoes data back.
pub struct LoopbackDevice {
    address: u8,
    configuration: u8,
    buf: VecDeque<u8>,
    setup_state: SetupState,
}

impl LoopbackDevice {
    pub fn new() -> Self {
        Self {
            address: 0,
            configuration: 0,
            buf: VecDeque::new(),
            setup_state: SetupState::Idle,
        }
    }

    fn descriptor(dtype: u8, idx: u8) -> Option<Vec<u8>> {
        match (dtype, idx) {
            (1, _) => Some(DEVICE_DESC.to_vec()),
            (2, _) => Some(CONFIG_DESC.to_vec()),
            (3, 0) => Some(vec![4, 3, 0x09, 0x04]),
            (3, 1) => {
                let mut d = vec![(2 + PRODUCT.len() * 2) as u8, 3];
                for u in PRODUCT.encode_utf16() {
                    d.extend_from_slice(&u.to_le_bytes());
                }
                Some(d)
            }
            _ => None,
        }
    }

    fn apply_pending(&mut self) {
        match self.setup_state {
            SetupState::SetAddress(a) => self.address = a,
            SetupState::SetConfiguration(c) => self.configuration = c,
            _ => {}
        }
        self.setup_state = SetupState::Idle;
    }
}

impl Default for LoopbackDevice {
    fn default() -> Self {
        Self::new()
    }
}

impl UsbPeripheral for LoopbackDevice {
    fn address(&self) -> u8 {
        self.address
    }

    fn setup(&mut self, packet: &[u8]) -> Reply {
        if packet.len() < 8 {
            return Reply::Stall;
        }
        let (rt, req) = (packet[0], packet[1]);
        let value = u16::from_le_bytes([packet[2], packet[3]]);
        let len = u16::from_le_bytes([packet[6], packet[7]]);
        self.setup_state = match (rt, req) {
            (0x00, 5) => SetupState::SetAddress(value as u8),
            (0x00, 9) => SetupState::SetConfiguration(value as u8),
            (0x80, 6) => SetupState::GetDescriptor {
                dtype: (value >> 8) as u8,
                idx: value as u8,
                len,
            },
            (0x80, 8) => SetupState::GetConfiguration,
            (0x80, 0) => SetupState::GetStatus,
            _ => return Reply::Stall,
        };
        Reply::Ack
    }

    fn control_in(&mut self, status: bool) -> Reply {
        if status {
            self.apply_pending();
            return Reply::Data(vec![]);
        }
        let reply = match self.setup_state {
            SetupState::GetDescriptor { dtype, idx, len } => match Self::descriptor(dtype, idx) {
                Some(mut d) => {
                    d.truncate(len as usize);
                    Reply::Data(d)
                }
                None => Reply::Stall,
            },
            SetupState::GetConfiguration => Reply::Data(vec![self.configuration]),
            SetupState::GetStatus => Reply::Data(vec![0, 0]),
            _ => return Reply::Nak,
        };
        self.setup_state = SetupState::Idle;
        reply
    }

    fn control_out(&mut self, _data: &[u8], status: bool) -> Reply {
        if status {
            self.apply_pending();
        }
        Reply::Ack
    }

    fn bulk_in(&mut self, endpoint: u8) -> Reply {
        if endpoint != 1 {
            return Reply::Stall;
        }
        if self.buf.is_empty() {
            return Reply::Nak;
        }
        let n = self.buf.len().min(64);
        Reply::Data(self.buf.drain(..n).collect())
    }

    fn bulk_out(&mut self, endpoint: u8, data: &[u8]) -> Reply {
        if endpoint != 2 {
            return Reply::Stall;
        }
        self.buf.extend(data);
        Reply::Ack
    }

    fn reset(&mut self) {
        self.address = 0;
        self.configuration = 0;
        self.buf.clear();
        self.setup_state = SetupState::Idle;
    }
}
