use super::{DataWithLength, Symbol};

#[derive(Debug, Clone)]
pub struct EventTime {
    pub use_if_late: bool, // 1 bit
    pub time: f32,         // 32 bits
}

#[derive(Debug, Clone)]
pub struct InstrEvent {
    #[allow(unused)]
    pub(crate) has_label: bool, // 1 bit,
    pub label: Option<Symbol>,
    pub iname_sym: Symbol,
    pub dur: f32,     // 32 bits
    pub num_pf: u8,   // 8 bits
    pub pf: Vec<f32>, // f32 pf[num_pf]
}

#[derive(Debug, Clone)]
pub struct ControlEvent {
    #[allow(unused)]
    pub(crate) has_label: bool, // 1 bit
    pub label: Option<Symbol>,
    pub varsym: Symbol,
    pub value: f32, // 32 bits
}

#[derive(Debug, Clone)]
pub struct TableEventContent {
    pub tgen: u8, // what the fuck?
    #[allow(unused)]
    pub(crate) refers_to_sample: bool, // 1 bit
    pub table_sym: Option<Symbol>,
    pub num_pf: u16, // 16 bits
    // if tgen == 0x7D {
    pub size: Option<f32>,       // 32 bits
    pub ft: Option<Vec<Symbol>>, // symbol ft[num_pf - 1]
    // } else {
    pub pf: Option<Vec<f32>>, // f32 pf[num_pf]
                              // }
}

#[derive(Debug, Clone)]
pub struct TableEvent {
    pub tname: Symbol,
    pub destroy: bool,
    // if !destroy {
    pub content: Option<TableEventContent>, //}
}

#[derive(Debug, Clone)]
pub enum Event {
    Inst(InstrEvent),
    Control(ControlEvent),
    Table(TableEvent),
    End(/*fixed at nothing */),
    Tempo {
        tempo: f32, // 32 bits
    },
}

impl Event {
    pub fn get_type(&self) -> u8 {
        match self {
            Self::Inst(_) => 0b000,
            Self::Control(_) => 0b001,
            Self::Table(_) => 0b010,
            Self::End() => 0b100,
            Self::Tempo { .. } => 0b101,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScoreLine {
    #[allow(unused)]
    pub(crate) has_time: bool, // 1 bit
    pub event_time: Option<EventTime>,
    pub high_priority: bool, // 1 bit
    #[allow(unused)]
    pub(crate) event_type: u8, // 3 bits
    pub event: Event,
}

pub type ScoreFile = DataWithLength<u32, ScoreLine>;
