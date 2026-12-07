use super::Symbol;

#[derive(Debug, Clone)]
pub struct SampleLoop {
    pub loopstart: u32, // 24 bits
    pub loopend: u32,   // 24 bits
}

#[derive(Debug, Clone)]
pub struct Sample {
    pub sample_name_sym: Symbol,
    pub length: u32, // 24 bits
    #[allow(unused)]
    pub(crate) has_srate: bool, // 1 bit
    // if has_srate {
    pub srate: Option<u32>, // 17 bits
    //}
    #[allow(unused)]
    pub(crate) has_loop: bool, // 1 bit
    // if has_loop {
    pub sample_loop: Option<SampleLoop>,
    //}
    #[allow(unused)]
    pub(crate) has_base: bool, // 1 bit
    // if has_base {
    pub basecps: Option<f32>, // 32 bits
    //}
    pub float_sample: bool, // 1 bit
    // if float_sample {
    pub float_sample_data: Option<Vec<f32>>, // f32 float_sample_data[length]
    // } else {
    pub sample_data: Option<Vec<i16>>, // u16 sample_data[length]
                                       // }
}
