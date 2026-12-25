use crate::boot;
use crate::bus::{FrozenDevice, MAX_DEVICES};
use crate::error::{Error, Result};
use mt_devices::virtio::MmioState;
use mt_devices::{Image, ImageState, NetState, SerialState, VsockState, bounded};
use mt_kvm::{SealedMemory, VmState};
use serde::{Deserialize, Serialize};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

/// Una máquina congelada de la que se sacan clones. No cambia nunca: ni su memoria ni su disco.
#[derive(Clone, Debug)]
pub struct Template {
    pub(crate) memory: SealedMemory,
    pub(crate) vm: VmState,
    pub(crate) serial: SerialState,
    pub(crate) devices: Vec<FrozenDevice>,
}

/// Una [`Template`] sin sus ficheros, para mandarla a otro proceso del mismo equipo.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TemplateState {
    vm: VmState,
    serial: SerialState,
    #[serde(deserialize_with = "bounded::<_, _, MAX_DEVICES>")]
    devices: Vec<DeviceState>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum DeviceState {
    Disk(MmioState, ImageState),
    Channel(MmioState, VsockState),
    Network(MmioState, NetState),
}

impl Template {
    /// La plantilla por partes. Los ficheros van en el orden en que los espera [`Template::import`].
    #[must_use]
    pub fn export(&self) -> (TemplateState, Vec<BorrowedFd<'_>>) {
        let mut files = vec![self.memory.as_fd()];
        let devices = self.devices.iter().map(|device| match device {
            FrozenDevice::Disk(registers, image) => {
                let (image, image_files) = image.export();
                files.extend(image_files);
                DeviceState::Disk(registers.clone(), image)
            }
            FrozenDevice::Channel(registers, state) => {
                DeviceState::Channel(registers.clone(), state.clone())
            }
            FrozenDevice::Network(registers, state) => {
                DeviceState::Network(registers.clone(), state.clone())
            }
        });
        let state = TemplateState {
            devices: devices.collect(),
            vm: self.vm.clone(),
            serial: self.serial.clone(),
        };
        (state, files)
    }

    /// Rehace una plantilla que llega de otro proceso, del que no hay que fiarse: el invitado podría
    /// haberlo tomado. Aquí se comprueban los ficheros; los registros de los dispositivos y de la CPU,
    /// al sacar cada clon.
    pub fn import(state: TemplateState, files: Vec<OwnedFd>) -> Result<Self> {
        const MISSING: Error = Error::Template("it lacks files");
        let mut files = files.into_iter();
        let memory = SealedMemory::from_fd(files.next().ok_or(MISSING)?)?;
        boot::check_memory(memory.size())?;
        let mut devices = Vec::new();
        for device in state.devices {
            devices.push(match device {
                DeviceState::Disk(registers, image) => {
                    let count = image.file_count();
                    if files.len() < count {
                        return Err(MISSING);
                    }
                    let image = Image::import(image, files.by_ref().take(count).collect());
                    FrozenDevice::Disk(registers, image.map_err(Error::Layer)?)
                }
                DeviceState::Channel(registers, state) => FrozenDevice::Channel(registers, state),
                DeviceState::Network(registers, state) => FrozenDevice::Network(registers, state),
            });
        }
        if files.next().is_some() {
            return Err(Error::Template("it has files that belong to nothing"));
        }
        Ok(Self {
            memory,
            vm: state.vm,
            serial: state.serial,
            devices,
        })
    }
}

/// Dicen qué partes hay que darle a cada clon en [`Fresh`](crate::Fresh).
impl TemplateState {
    #[must_use]
    pub fn has_disk(&self) -> bool {
        let is_disk = |device: &DeviceState| matches!(device, DeviceState::Disk(..));
        self.devices.iter().any(is_disk)
    }

    #[must_use]
    pub fn has_channel(&self) -> bool {
        let is_channel = |device: &DeviceState| matches!(device, DeviceState::Channel(..));
        self.devices.iter().any(is_channel)
    }

    #[must_use]
    pub fn has_network(&self) -> bool {
        let is_network = |device: &DeviceState| matches!(device, DeviceState::Network(..));
        self.devices.iter().any(is_network)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_cannot_bring_devices_without_end() {
        // A base de ceros se entiende todo, y lo último es cuántos dispositivos hay.
        let is_whole = |len: &usize| {
            let zeros = vec![0; *len];
            let read = postcard::take_from_bytes::<TemplateState>(&zeros);
            read.is_ok_and(|(_, rest)| rest.is_empty())
        };
        let len = (1..10_000).find(is_whole).unwrap();
        let read = |count: usize| {
            let mut bytes = vec![0; len + count * 100];
            bytes[len - 1] = count as u8;
            postcard::take_from_bytes::<TemplateState>(&bytes).map(|(state, _)| state.devices.len())
        };
        assert_eq!(read(MAX_DEVICES), Ok(MAX_DEVICES));
        assert!(read(MAX_DEVICES + 1).is_err());
    }
}
