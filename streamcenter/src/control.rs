/// Typed feedback scoped to the current publication.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StreamControl {
    RequestKeyFrame,
    RequestLayerKeyFrame { layer_id: String },
}
