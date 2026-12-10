//! This is the configuration module it contains configuration entries for the kernel

use std::collections::HashSet;

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub struct KernelConfig {
    /// The convenience name of the machine
    pub machine_name: String,
    /// Should acpi support be compiled into the kernel?
    pub acpi: bool,
    /// Should gdbstub support be enabled?
    pub gdbstub: bool,
    /// Should memory management debugging be enabled?
    pub mm_debug: bool,
    /// Should the kernel test functionality be enabled?
    pub test: bool,
    /// Should network functionality be included?
    pub network: bool,
    /// Should the network stack print every frame it sends and receives?
    ///
    /// These dumps are the noisiest thing the kernel produces on a busy segment, and they are not
    /// free: the receive loop formats and writes a frame while every other task waits for it to
    /// come back, so a machine that is being watched can receive far less than one that is not.
    /// The rest of the network logging is left to `DEBUG_PRINT`, which the console turns on and
    /// off at run time; this is a per-machine choice, because the dumps are worth their cost only
    /// while someone is reading them.
    #[serde(default)]
    pub net_frame_prints: bool,
    /// What modules should be compiled into the kernel
    pub modules: HashSet<String>,
}

impl KernelConfig {
    /// Returns the architecture that is supposed to be used for the machine
    #[allow(dead_code)]
    pub fn get_arch(&self) -> String {
        match self.machine_name.as_str() {
            "stm32f769i-disco" => "arm",
            "pc64" => "x86_64",
            _ => "unknown",
        }
        .to_string()
    }

    /// Returns the string value of a field by name, as it would be in the serialized format
    pub fn check_field(&self, field: &str, valcheck: &str) -> bool {
        let toml = toml::to_string(self).expect("Fail 1");
        let toml = toml.parse::<toml::Table>().expect("Fail 2");
        let tomlcheck = format!("{} = '{}'", field, valcheck);
        let valcheck = tomlcheck.parse::<toml::Value>().expect("Fail 3");
        if !toml.contains_key(field) {
            panic!("Field not present in kernel config");
        }
        let config_val = format!("{} = '{}'", field, toml.get(field).unwrap());
        let config_val = config_val.parse::<toml::Value>().expect("Fail 4");
        valcheck == config_val
    }
}
