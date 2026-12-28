//! The PL011 UART. It is a full-enough PrimeCell for Linux's `amba-pl011` driver
//! to bind and bring up `ttyAMA0`: it answers the PrimeCell/peripheral ID reads the
//! AMBA bus matches on, models the control and interrupt registers, and has a
//! receive FIFO fed by the host. That is what turns earlycon-only output into a
//! real interactive console. The VM owns it directly because the run loop
//! introspects its interrupt line.

use std::collections::VecDeque;

/// Starts the message in which the guest's init reports the command's exit code:
/// this, the code in decimal, and a BEL. It has the form of a terminal control
/// string, so a console that does not know it shows nothing.
pub const EXIT_MARK: &[u8] = b"\x1b]amber-exit;";

/// A PL011 PrimeCell UART, enough for an interactive console: TX to a host sink,
/// an RX FIFO fed by `push_rx`, the control/mask/status registers the driver
/// drives, and the AMBA ID registers it probes. The single interrupt line is
/// level-triggered; the run loop reads `irq_level` and drives the GIC.
pub struct Pl011 {
    out: Box<dyn std::io::Write + Send>,
    rx: VecDeque<u8>,
    cr: u32,   // control
    imsc: u32, // interrupt mask set/clear (1 = enabled)
    ris: u32,  // raw interrupt status
    ibrd: u32,
    fbrd: u32,
    lcr_h: u32,
    ifls: u32,
    // Console-output trigger: when `marker` is non-empty, `marked` latches the
    // first time the guest's TX stream ends with it. The run loop uses this to
    // snapshot exactly when the guest announces readiness (deterministic, unlike
    // a wall-clock delay). `tx_tail` is the last `marker.len()` bytes written.
    marker: Vec<u8>,
    tx_tail: VecDeque<u8>,
    marked: bool,
    /// Output held back because it may be the start of an exit report.
    held: Vec<u8>,
    exit_code: Option<u8>,
}

impl Pl011 {
    // Register offsets.
    const DR: u64 = 0x000;
    const FR: u64 = 0x018;
    const IBRD: u64 = 0x024;
    const FBRD: u64 = 0x028;
    const LCR_H: u64 = 0x02c;
    const CR: u64 = 0x030;
    const IFLS: u64 = 0x034;
    const IMSC: u64 = 0x038;
    const RIS: u64 = 0x03c;
    const MIS: u64 = 0x040;
    const ICR: u64 = 0x044;

    // FR bits.
    const FR_RXFE: u64 = 1 << 4; // receive FIFO empty
    const FR_TXFE: u64 = 1 << 7; // transmit FIFO empty

    // Interrupt bits (RIS/MIS/IMSC/ICR): RX (4) and receive-timeout (6).
    const INT_RX: u32 = 1 << 4;
    const INT_RT: u32 = 1 << 6;

    // PrimeCell PL011 identification, low byte of each word. The AMBA bus reads
    // these to bind the driver; without them ttyAMA0 never registers.
    const ID: [(u64, u8); 8] = [
        (0xfe0, 0x11), (0xfe4, 0x10), (0xfe8, 0x14), (0xfec, 0x00), // PeriphID0..3
        (0xff0, 0x0d), (0xff4, 0xf0), (0xff8, 0x05), (0xffc, 0xb1), // PCellID0..3
    ];

    pub fn new(out: Box<dyn std::io::Write + Send>) -> Self {
        Self {
            out,
            rx: VecDeque::new(),
            cr: 0,
            imsc: 0,
            ris: 0,
            ibrd: 0,
            fbrd: 0,
            lcr_h: 0,
            ifls: 0,
            marker: Vec::new(),
            tx_tail: VecDeque::new(),
            marked: false,
            held: Vec::new(),
            exit_code: None,
        }
    }

    /// Arm a console-output trigger: `marked()` latches once the guest's TX
    /// stream ends with `marker`. Empty disables it.
    pub fn arm_marker(&mut self, marker: Vec<u8>) {
        self.marker = marker;
        self.tx_tail.clear();
        self.marked = false;
    }

    /// Whether the armed marker has appeared in the guest's console output.
    pub fn marked(&self) -> bool {
        self.marked
    }

    /// The exit code the guest reported last. A program can print a report too, but
    /// init prints its own after the program has ended.
    pub fn exit_code(&self) -> Option<u8> {
        self.exit_code
    }

    /// Push a received byte from the host into the RX FIFO and raise the raw RX
    /// interrupt. The run loop calls `irq_level` afterwards to update the GIC.
    pub fn push_rx(&mut self, byte: u8) {
        self.rx.push_back(byte);
        self.ris |= Self::INT_RX | Self::INT_RT;
    }

    /// The current interrupt line level: any unmasked status bit set.
    pub fn irq_level(&self) -> bool {
        self.ris & self.imsc != 0
    }

    /// The configuration registers, for a snapshot. The RX FIFO and raw status are
    /// transient (refilled by new input), but the control/mask/baud/line registers
    /// the guest's driver programmed must survive a restore — without `imsc` the RX
    /// interrupt stays masked and console input never wakes the guest.
    pub fn regs(&self) -> [u32; 6] {
        [self.cr, self.imsc, self.ibrd, self.fbrd, self.lcr_h, self.ifls]
    }

    /// Restore the configuration registers captured by [`regs`].
    pub fn set_regs(&mut self, r: [u32; 6]) {
        self.cr = r[0];
        self.imsc = r[1];
        self.ibrd = r[2];
        self.fbrd = r[3];
        self.lcr_h = r[4];
        self.ifls = r[5];
    }

    /// Pass a byte of guest output to the console, unless it belongs to an exit
    /// report.
    fn show(&mut self, byte: u8) {
        self.held.push(byte);
        let possible = match self.held.strip_prefix(EXIT_MARK) {
            None => EXIT_MARK.starts_with(&self.held),
            Some([digits @ .., 0x07]) => {
                let code = std::str::from_utf8(digits).ok().and_then(|d| d.parse().ok());
                if code.is_some() {
                    self.exit_code = code;
                    self.held.clear();
                    return;
                }
                false
            }
            Some(digits) => digits.len() <= 3 && digits.iter().all(u8::is_ascii_digit),
        };
        if possible {
            return;
        }
        // The mark's first byte appears only once in it, so of the bytes held only
        // the newest can start another report.
        let keep = usize::from(byte == EXIT_MARK[0]);
        let rest = self.held.split_off(self.held.len() - keep);
        let _ = self.out.write_all(&self.held);
        let _ = self.out.flush();
        self.held = rest;
    }

    pub fn read(&mut self, offset: u64, _size: u8) -> u64 {
        if let Some(&(_, v)) = Self::ID.iter().find(|&&(off, _)| off == offset) {
            return v as u64;
        }
        match offset {
            Self::DR => {
                let byte = self.rx.pop_front().unwrap_or(0);
                if self.rx.is_empty() {
                    self.ris &= !(Self::INT_RX | Self::INT_RT);
                }
                byte as u64
            }
            // TX always ready/empty; RXFE set when the receive FIFO is empty.
            Self::FR => {
                let mut fr = Self::FR_TXFE;
                if self.rx.is_empty() {
                    fr |= Self::FR_RXFE;
                }
                fr
            }
            Self::RIS => self.ris as u64,
            Self::MIS => (self.ris & self.imsc) as u64,
            Self::IMSC => self.imsc as u64,
            Self::CR => self.cr as u64,
            Self::IBRD => self.ibrd as u64,
            Self::FBRD => self.fbrd as u64,
            Self::LCR_H => self.lcr_h as u64,
            Self::IFLS => self.ifls as u64,
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u64, _size: u8, value: u64) {
        let v32 = value as u32;
        match offset {
            Self::DR => {
                let byte = value as u8;
                self.show(byte);
                if !self.marker.is_empty() && !self.marked {
                    self.tx_tail.push_back(byte);
                    while self.tx_tail.len() > self.marker.len() {
                        self.tx_tail.pop_front();
                    }
                    if self.tx_tail.len() == self.marker.len()
                        && self.tx_tail.iter().eq(self.marker.iter())
                    {
                        self.marked = true;
                    }
                }
            }
            Self::IMSC => self.imsc = v32,
            Self::CR => self.cr = v32,
            Self::IBRD => self.ibrd = v32,
            Self::FBRD => self.fbrd = v32,
            Self::LCR_H => self.lcr_h = v32,
            Self::IFLS => self.ifls = v32,
            // Write-1-to-clear the raw interrupt status.
            Self::ICR => self.ris &= !v32,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl011() -> Pl011 {
        Pl011::new(Box::new(std::io::sink()))
    }
    fn tx(p: &mut Pl011, s: &str) {
        for b in s.bytes() {
            p.write(Pl011::DR, 1, b as u64);
        }
    }

    #[test]
    fn marker_latches_when_tx_ends_with_it() {
        let mut p = pl011();
        p.arm_marker(b"__AMBER_READY__".to_vec());
        assert!(!p.marked());
        tx(&mut p, "boot noise\n__AMBER_READY__");
        assert!(p.marked(), "should latch as soon as the sentinel passes through");
    }

    #[test]
    fn marker_ignores_unrelated_output_and_survives_trailing_bytes() {
        let mut p = pl011();
        p.arm_marker(b"MARK".to_vec());
        tx(&mut p, "near misses: MARZ MAR mark "); // no exact "MARK" substring
        assert!(!p.marked());
        tx(&mut p, "MARK"); // exact window now matches
        assert!(p.marked());
        tx(&mut p, "\nmore output"); // stays latched
        assert!(p.marked());
    }

    #[derive(Clone, Default)]
    struct Console(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Console {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(b)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn report(code: &str) -> String {
        format!("{}{code}\x07", std::str::from_utf8(EXIT_MARK).unwrap())
    }

    /// What the console shows for `guest` output, and the exit code taken from it.
    fn shown(guest: &str) -> (String, Option<u8>) {
        let console = Console::default();
        let mut p = Pl011::new(Box::new(console.clone()));
        tx(&mut p, guest);
        let text = String::from_utf8(console.0.lock().unwrap().clone()).unwrap();
        (text, p.exit_code())
    }

    #[test]
    fn an_exit_report_is_read_and_not_shown() {
        for code in [0u8, 7, 137, 255] {
            let guest = format!("out\x1b{}after", report(&code.to_string()));
            assert_eq!(shown(&guest), ("out\x1bafter".into(), Some(code)));
        }
    }

    #[test]
    fn a_program_cannot_replace_the_report_of_init() {
        assert_eq!(shown(&format!("{}{}", report("0"), report("3"))).1, Some(3));
    }

    #[test]
    fn output_that_only_resembles_a_report_is_shown() {
        let near = &report("7")[..report("7").len() - 1];
        for guest in [
            "\x1b[31mred\x1b[0m\n".to_string(),
            report(""),
            report("256"),
            report("1000"),
            report("1x"),
            format!("{near}\n"),
        ] {
            assert_eq!(shown(&guest), (guest.clone(), None));
        }
    }

    #[test]
    fn no_marker_means_never_marked() {
        let mut p = pl011();
        tx(&mut p, "anything at all");
        assert!(!p.marked());
    }
}
