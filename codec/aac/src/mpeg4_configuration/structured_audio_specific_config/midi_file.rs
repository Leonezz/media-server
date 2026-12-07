use super::DataWithLength;

// u24 length and u8 data
pub type MidiEvent = DataWithLength<u32, u8>;
pub type MidiFile = DataWithLength<u32, u8>;
