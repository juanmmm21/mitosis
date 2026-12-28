use serde::{Deserialize, Serialize};
use std::io::{self, Write};

const DATA: u8 = 0;
const INTERRUPT_ENABLE: u8 = 1;
const INTERRUPT_ID: u8 = 2;
const LINE_CONTROL: u8 = 3;
const MODEM_CONTROL: u8 = 4;
const LINE_STATUS: u8 = 5;
const MODEM_STATUS: u8 = 6;
const SCRATCH: u8 = 7;

const IER_TRANSMIT_EMPTY: u8 = 0x02;
const IIR_NONE: u8 = 0x01;
const IIR_TRANSMIT_EMPTY: u8 = 0x02;
const IIR_FIFO_ENABLED: u8 = 0xc0;
const FCR_FIFO_ENABLE: u8 = 0x01;
const LCR_DIVISOR_ACCESS: u8 = 0x80;
const MCR_LOOPBACK: u8 = 0x10;
const LSR_TRANSMITTER_IDLE: u8 = 0x60;
const MSR_CONNECTED: u8 = 0xb0;

/// UART 16550A de solo salida: lo que escribe el invitado va a `output`.
#[derive(Debug)]
pub struct Serial<W> {
    output: W,
    state: SerialState,
}

/// Lo que el invitado ha dejado puesto en una [`Serial`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialState {
    interrupt_enable: u8,
    fifo_enabled: bool,
    line_control: u8,
    modem_control: u8,
    scratch: u8,
    divisor: [u8; 2],
    transmit_empty_pending: bool,
}

impl<W: Write> Serial<W> {
    pub const PORT_COUNT: u16 = 8;

    pub fn new(output: W) -> Self {
        let state = SerialState {
            interrupt_enable: 0,
            fifo_enabled: false,
            line_control: 0,
            modem_control: 0,
            scratch: 0,
            divisor: [0x0c, 0],
            transmit_empty_pending: false,
        };
        Self::restore(output, state)
    }

    pub fn restore(output: W, state: SerialState) -> Self {
        Self { output, state }
    }

    pub fn save(&self) -> SerialState {
        self.state.clone()
    }

    /// Escribe un registro. Devuelve `true` si hay que lanzar la interrupción.
    pub fn write(&mut self, register: u8, value: u8) -> io::Result<bool> {
        match register {
            DATA | INTERRUPT_ENABLE if self.divisor_access() => {
                self.state.divisor[usize::from(register)] = value;
            }
            DATA => {
                // En bucle local el byte no sale por la línea: lo usa Linux para probar el chip.
                if self.state.modem_control & MCR_LOOPBACK == 0 {
                    self.output.write_all(&[value])?;
                    self.output.flush()?;
                }
                return Ok(self.raise_transmit_empty());
            }
            INTERRUPT_ENABLE => {
                let newly_enabled = value & !self.state.interrupt_enable & IER_TRANSMIT_EMPTY != 0;
                self.state.interrupt_enable = value & 0x0f;
                if newly_enabled {
                    return Ok(self.raise_transmit_empty());
                }
            }
            INTERRUPT_ID => self.state.fifo_enabled = value & FCR_FIFO_ENABLE != 0,
            LINE_CONTROL => self.state.line_control = value,
            MODEM_CONTROL => self.state.modem_control = value & 0x1f,
            SCRATCH => self.state.scratch = value,
            _ => {}
        }
        Ok(false)
    }

    pub fn read(&mut self, register: u8) -> u8 {
        match register {
            DATA | INTERRUPT_ENABLE if self.divisor_access() => {
                self.state.divisor[usize::from(register)]
            }
            INTERRUPT_ENABLE => self.state.interrupt_enable,
            INTERRUPT_ID => {
                let fifo = if self.state.fifo_enabled {
                    IIR_FIFO_ENABLED
                } else {
                    0
                };
                // Leer este registro da por atendida la interrupción de transmisor vacío.
                let cause = if std::mem::take(&mut self.state.transmit_empty_pending) {
                    IIR_TRANSMIT_EMPTY
                } else {
                    IIR_NONE
                };
                fifo | cause
            }
            LINE_CONTROL => self.state.line_control,
            MODEM_CONTROL => self.state.modem_control,
            LINE_STATUS => LSR_TRANSMITTER_IDLE,
            MODEM_STATUS if self.state.modem_control & MCR_LOOPBACK != 0 => {
                self.looped_modem_status()
            }
            MODEM_STATUS => MSR_CONNECTED,
            SCRATCH => self.state.scratch,
            _ => 0,
        }
    }

    fn divisor_access(&self) -> bool {
        self.state.line_control & LCR_DIVISOR_ACCESS != 0
    }

    fn raise_transmit_empty(&mut self) -> bool {
        self.state.transmit_empty_pending = self.state.interrupt_enable & IER_TRANSMIT_EMPTY != 0;
        self.state.transmit_empty_pending
    }

    /// En bucle local, las salidas DTR, RTS, OUT1 y OUT2 vuelven como DSR, CTS, RI y DCD.
    fn looped_modem_status(&self) -> u8 {
        let control = self.state.modem_control;
        ((control & 0x01) << 5)
            | ((control & 0x02) << 3)
            | ((control & 0x04) << 4)
            | ((control & 0x08) << 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn data_reaches_the_output() {
        let mut serial = Serial::new(Vec::new());
        for byte in *b"ok" {
            assert!(!serial.write(DATA, byte).unwrap());
        }
        assert_eq!(serial.output, b"ok");
    }

    #[test]
    fn divisor_and_loopback_writes_stay_inside() {
        let mut serial = Serial::new(Vec::new());
        serial.write(LINE_CONTROL, LCR_DIVISOR_ACCESS).unwrap();
        serial.write(DATA, 0x01).unwrap();
        assert_eq!(serial.read(DATA), 0x01);
        serial.write(LINE_CONTROL, 0x03).unwrap();
        serial.write(MODEM_CONTROL, MCR_LOOPBACK | 0x0a).unwrap();
        serial.write(DATA, b'x').unwrap();
        assert!(serial.output.is_empty());
        assert_eq!(serial.read(MODEM_STATUS), 0x90);
    }

    #[test]
    fn registers_read_back_what_the_chip_keeps() {
        let mut serial = Serial::new(Vec::new());
        for (register, written, read) in [
            (INTERRUPT_ENABLE, 0xfd, 0x0d),
            (LINE_CONTROL, 0x1b, 0x1b),
            (MODEM_CONTROL, 0xeb, 0x0b),
            (SCRATCH, 0xa5, 0xa5),
            (LINE_STATUS, 0, 0x60),
            (MODEM_STATUS, 0, 0xb0),
            (INTERRUPT_ID, 0x07, 0xc1),
            (INTERRUPT_ID, 0x06, 0x01),
        ] {
            assert!(!serial.write(register, written).unwrap());
            assert_eq!(serial.read(register), read, "register {register}");
        }
        assert_eq!(serial.read(DATA), 0);
    }

    #[test]
    fn without_loopback_the_other_side_is_always_there() {
        let mut serial = Serial::new(Vec::new());
        for control in [0, 0x01, 0x0f] {
            serial.write(MODEM_CONTROL, control).unwrap();
            assert_eq!(serial.read(MODEM_STATUS), MSR_CONNECTED);
        }
    }

    #[test]
    fn each_looped_signal_comes_back_on_its_own_line() {
        let mut serial = Serial::new(Vec::new());
        for (output, input) in [(0, 0), (1, 0x20), (2, 0x10), (4, 0x40), (8, 0x80)] {
            serial.write(MODEM_CONTROL, MCR_LOOPBACK | output).unwrap();
            assert_eq!(serial.read(MODEM_STATUS), input, "output {output}");
        }
    }

    #[test]
    fn only_the_transmit_interrupt_is_raised() {
        let mut serial = Serial::new(Vec::new());
        assert!(!serial.write(INTERRUPT_ENABLE, 0x0d).unwrap());
        assert!(serial.write(INTERRUPT_ENABLE, 0x0f).unwrap());
        assert_eq!(serial.read(INTERRUPT_ID), IIR_TRANSMIT_EMPTY);
        // Quitar o poner las demás no la repite.
        assert!(!serial.write(INTERRUPT_ENABLE, 0x02).unwrap());
        assert!(!serial.write(INTERRUPT_ENABLE, 0x03).unwrap());
        assert_eq!(serial.read(INTERRUPT_ID), IIR_NONE);
    }

    #[test]
    fn transmit_interrupt_is_raised_once_per_byte_and_cleared_by_reading_it() {
        let mut serial = Serial::new(Vec::new());
        assert!(serial.write(INTERRUPT_ENABLE, IER_TRANSMIT_EMPTY).unwrap());
        assert!(!serial.write(INTERRUPT_ENABLE, IER_TRANSMIT_EMPTY).unwrap());
        assert_eq!(serial.read(INTERRUPT_ID), IIR_TRANSMIT_EMPTY);
        assert_eq!(serial.read(INTERRUPT_ID), IIR_NONE);
        assert!(serial.write(DATA, b'a').unwrap());
    }

    #[test]
    fn a_restored_port_goes_on_with_a_pending_interrupt() {
        let mut serial = Serial::new(Vec::new());
        serial.write(SCRATCH, 0x5a).unwrap();
        serial.write(INTERRUPT_ENABLE, IER_TRANSMIT_EMPTY).unwrap();
        let mut restored = Serial::restore(Vec::new(), serial.save());
        assert_eq!(restored.read(SCRATCH), 0x5a);
        assert_eq!(restored.read(INTERRUPT_ID), IIR_TRANSMIT_EMPTY);
        assert!(restored.write(DATA, b'a').unwrap());
    }

    proptest! {
        #[test]
        fn any_guest_access_is_harmless(accesses in prop::collection::vec((any::<u8>(), any::<Option<u8>>()), 0..200)) {
            let mut serial = Serial::new(Vec::new());
            for (register, value) in accesses {
                match value {
                    Some(value) => { serial.write(register, value).unwrap(); }
                    None => { serial.read(register); }
                }
            }
        }
    }
}
