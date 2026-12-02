use crate::{OptionSlabIndex, SlabIndex, State, StateTypeSize, names::DecodeName};
use fswalk::NodeFileType;
use serde::{
    Deserialize, Serialize,
    de::{self, SeqAccess, Visitor},
    ser::SerializeTuple,
};
use std::{fmt, num::NonZeroU32};
use thin_vec::ThinVec;

#[derive(Debug, Clone, Copy)]
pub(crate) struct NameAndParent {
    ptr: *const u8,
    // Length of the filename should not be larger than 256 chars(macOS, Linux,
    // Window, BSD) should be enough.
    len: u32,
    parent: OptionSlabIndex,
}

unsafe impl Send for NameAndParent {}
unsafe impl Sync for NameAndParent {}

impl Serialize for NameAndParent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut s = serializer.serialize_tuple(2)?;
        s.serialize_element(self.as_str())?;
        s.serialize_element(&self.parent)?;
        s.end()
    }
}

impl<'de> serde::de::Deserialize<'de> for NameAndParent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        struct NameAndParentVisitor;

        impl<'de> Visitor<'de> for NameAndParentVisitor {
            type Value = NameAndParent;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a tuple of (string, OptionSlabIndex)")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let (ptr, len) = seq
                    .next_element_seed(DecodeName)?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let parent: OptionSlabIndex = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;

                NameAndParent::from_raw(ptr, len, parent).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_tuple(2, NameAndParentVisitor)
    }
}

impl NameAndParent {
    pub(crate) fn new(s: &'static str, parent: OptionSlabIndex) -> Self {
        Self::from_raw(s.as_ptr(), s.len(), parent).expect("filename length exceeds u32")
    }

    pub(crate) fn from_raw(
        ptr: *const u8,
        len: usize,
        parent: OptionSlabIndex,
    ) -> Result<Self, &'static str> {
        let len = len.try_into().map_err(|_| "filename length exceeds u32")?;
        Ok(Self { ptr, len, parent })
    }

    pub(crate) fn raw_name(&self) -> (*const u8, usize) {
        (self.ptr, self.len as usize)
    }

    pub(crate) fn as_str(&self) -> &'static str {
        unsafe { std::str::from_raw_parts(self.ptr, self.len as usize) }
    }

    pub(crate) fn parent(&self) -> Option<SlabIndex> {
        self.parent.to_option()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SlabNode {
    name_and_parent: NameAndParent,
    pub children: ThinVec<SlabIndex>,
    pub metadata: SlabNodeMetadataCompact,
}

impl SlabNode {
    pub(crate) fn raw_name(&self) -> (*const u8, usize) {
        self.name_and_parent.raw_name()
    }

    pub(crate) fn name(&self) -> &'static str {
        self.name_and_parent.as_str()
    }

    pub fn parent(&self) -> Option<SlabIndex> {
        self.name_and_parent.parent()
    }

    pub fn file_type_hint(&self) -> NodeFileType {
        self.metadata.file_type_hint()
    }

    pub fn state(&self) -> State {
        self.metadata.state()
    }

    pub fn add_children(&mut self, children: SlabIndex) {
        if !self.children.contains(&children) {
            self.children.push(children);
        }
    }

    pub(crate) fn new(
        parent: Option<SlabIndex>,
        name: &'static str,
        metadata: SlabNodeMetadataCompact,
    ) -> Self {
        Self {
            name_and_parent: NameAndParent::new(name, OptionSlabIndex::from_option(parent)),
            children: ThinVec::new(),
            metadata,
        }
    }
}

/// SlabNodeMetadataCompact with state ensured to be Some
pub struct SlabNodeMetadata<'a>(&'a SlabNodeMetadataCompact);

impl<'a> SlabNodeMetadata<'a> {
    pub fn r#type(&self) -> fswalk::NodeFileType {
        self.0.state_type_and_size.r#type()
    }

    pub fn size(&self) -> i64 {
        self.0.state_type_and_size.size()
    }

    pub fn allocated_size(&self) -> i64 {
        if self.r#type() == NodeFileType::Dir {
            -1
        } else {
            self.0.allocated_size.min(i64::MAX as u64) as i64
        }
    }

    pub fn ctime(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.0.ctime)
    }

    pub fn mtime(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.0.mtime)
    }
}

/// Use a compact form so that
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub struct SlabNodeMetadataCompact {
    state_type_and_size: StateTypeSize,
    // Actually a Option<NonZeroU32>, but using u32 here due to https://github.com/serde-rs/serde/issues/1834
    ctime: u32,
    mtime: u32,
    allocated_size: u64,
}

impl SlabNodeMetadataCompact {
    pub fn unaccessible() -> Self {
        Self {
            state_type_and_size: StateTypeSize::unaccessible(),
            ctime: 0,
            mtime: 0,
            allocated_size: 0,
        }
    }

    /// A folder whose metadata cannot be read; folder filters still see it.
    pub fn unaccessible_dir() -> Self {
        Self {
            state_type_and_size: StateTypeSize::unaccessible_dir(),
            ..Self::unaccessible()
        }
    }

    pub fn some(
        fswalk::NodeMetadata {
            r#type,
            size,
            allocated_size,
            ctime,
            mtime,
        }: fswalk::NodeMetadata,
    ) -> Self {
        Self {
            state_type_and_size: StateTypeSize::some(r#type, size),
            allocated_size,
            ctime: ctime
                .and_then(|x| std::num::NonZeroU32::try_from(x).ok())
                .map(|x| x.get())
                .unwrap_or_default(),
            mtime: mtime
                .and_then(|x| std::num::NonZeroU32::try_from(x).ok())
                .map(|x| x.get())
                .unwrap_or_default(),
        }
    }

    pub fn none() -> Self {
        Self {
            state_type_and_size: StateTypeSize::none(),
            ctime: 0,
            mtime: 0,
            allocated_size: 0,
        }
    }

    pub fn state(&self) -> State {
        self.state_type_and_size.state()
    }

    pub fn as_ref(&self) -> Option<SlabNodeMetadata<'_>> {
        match self.state() {
            State::Some => Some(SlabNodeMetadata(self)),
            State::Unaccessible | State::None => None,
        }
    }

    pub fn is_some(&self) -> bool {
        matches!(self.state(), State::Some)
    }

    pub fn is_none(&self) -> bool {
        matches!(self.state(), State::None)
    }

    pub fn is_unaccessible(&self) -> bool {
        matches!(self.state(), State::Unaccessible)
    }

    pub fn file_type_hint(&self) -> NodeFileType {
        self.state_type_and_size.r#type()
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.state_type_and_size.is_valid()
    }
}

#[derive(Debug, Clone)]
pub struct SearchResultNode {
    pub path: std::path::PathBuf,
    pub metadata: SlabNodeMetadataCompact,
}
