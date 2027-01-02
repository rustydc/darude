//! Shared Cap'n Proto schema construction for dynamic providers.
//! Schemas are authored locally. The wire ordinals are explicit and append-only.
use anyhow::{ensure, Result};
use capnp::schema_capnp::{code_generator_request, node, type_};

/// Stable 64-bit capnp id derived from strings (top bit set, as capnp
/// requires for declared ids).
pub fn derive_id(parts: &[&str]) -> u64 {
    // FNV-1a over the joined parts — no crypto needed, just stable
    // spread; collisions across a single project's methods are
    // effectively impossible at these counts.
    let mut h: u64 = 0xcbf29ce484222325;
    for p in parts {
        for b in p.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h ^= 0x1f;
        h = h.wrapping_mul(0x100000001b3);
    }
    h | (1u64 << 63)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Text,
    Data,
    Int64,
    Float64,
    Bool,
    Record(u64),
    List(Box<Type>),
}
impl Type {
    pub fn list(self) -> Self {
        Self::List(Box::new(self))
    }
    fn write(&self, mut ty: type_::Builder) {
        match self {
            Type::Text => ty.set_text(()),
            Type::Data => ty.set_data(()),
            Type::Int64 => ty.set_int64(()),
            Type::Float64 => ty.set_float64(()),
            Type::Bool => ty.set_bool(()),
            Type::Record(id) => ty.init_struct().set_type_id(*id),
            Type::List(item) => item.write(ty.init_list().init_element_type()),
        }
    }
}
pub type Fields = Vec<(String, Type)>;
/// One method's field layout, shared by param and result structs.
struct Layout {
    data_words: u16,
    pointers: u16,
    /// (name, ty, slot offset) — offset units per capnp: pointer
    /// index for Text/Data, 64-bit word index for Int/Float, BIT for
    /// Bool.
    slots: Vec<(String, Type, u32)>,
}

fn layout(fields: &[(String, Type)]) -> Layout {
    let mut data_words: u16 = 0;
    let mut pointers: u16 = 0;
    let mut bools = 0u32;
    let mut slots = Vec::new();
    // Two passes so bools share one trailing word: scalars first.
    for (n, t) in fields {
        match t {
            Type::Text | Type::Data | Type::Record(_) | Type::List(_) => {
                slots.push((n.clone(), t.clone(), pointers as u32));
                pointers += 1;
            }
            Type::Int64 | Type::Float64 => {
                slots.push((n.clone(), t.clone(), data_words as u32));
                data_words += 1;
            }
            Type::Bool => {}
        }
    }
    let bool_word = data_words;
    for (n, t) in fields {
        if matches!(t, Type::Bool) {
            slots.push((n.clone(), t.clone(), bool_word as u32 * 64 + bools));
            bools += 1;
        }
    }
    if bools > 0 {
        data_words += bools.div_ceil(64) as u16;
    }
    // Slot order is irrelevant — build_struct walks `fields` in
    // declaration order and looks slots up by name.
    Layout { data_words, pointers, slots }
}

fn slot_for<'a>(l: &'a Layout, name: &str) -> &'a (String, Type, u32) {
    l.slots.iter().find(|(n, ..)| n == name).expect("slot")
}

/// Build one struct node (param or result) into `nb`.
pub fn build_struct(
    mut nb: node::Builder,
    id: u64,
    scope: u64,
    display: &str,
    fields: &[(String, Type)],
) {
    nb.set_id(id);
    nb.set_display_name(display);
    nb.set_scope_id(scope);
    let l = layout(fields);
    let mut st = nb.init_struct();
    st.set_data_word_count(l.data_words);
    st.set_pointer_count(l.pointers);
    st.set_is_group(false);
    st.set_discriminant_count(0);
    let mut fl = st.init_fields(fields.len() as u32);
    for (i, (name, ty)) in fields.iter().enumerate() {
        let mut f = fl.reborrow().get(i as u32);
        f.set_name(name);
        f.set_code_order(i as u16);
        f.reborrow().init_ordinal().set_explicit(i as u16);
        let (_, _, off) = slot_for(&l, name);
        let mut slot = f.init_slot();
        slot.set_offset(*off);
        ty.write(slot.reborrow().init_type());
        let mut dv = slot.init_default_value();
        match ty {
            Type::Text => dv.set_text(""),
            Type::Data => dv.set_data(b""),
            Type::Int64 => dv.set_int64(0),
            Type::Float64 => dv.set_float64(0.0),
            Type::Bool => dv.set_bool(false),
            Type::Record(_) => {
                dv.init_struct();
            }
            Type::List(_) => {
                dv.init_list();
            }
        }
    }
}

pub struct Method {
    pub ordinal: u16,
    pub name: String,
    pub doc: String,
    pub params: Fields,
    pub results: Fields,
}
pub struct Record {
    pub name: String,
    pub fields: Fields,
}
pub fn record_id(key: &str, name: &str) -> u64 {
    derive_id(&[key, "record", name])
}

fn unique<'a>(names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for n in names {
        ensure!(
            n.starts_with(|c: char| c.is_ascii_alphabetic())
                && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && seen.insert(n),
            "invalid or duplicate name {n}"
        );
    }
    Ok(())
}

/// Synthesize a complete, self-describing interface. Keep the key stable and
/// append methods and record fields in wire order. Version incompatible shapes.
pub fn interface(key: &str, methods: &[Method], records: &[Record]) -> Result<(u64, Vec<u8>)> {
    ensure!(methods.len() <= 4096 && records.len() <= 4096, "schema too large");
    unique(methods.iter().map(|m| m.name.as_str()))?;
    unique(records.iter().map(|r| r.name.as_str()))?;
    let ids = records.iter().map(|r| record_id(key, &r.name)).collect::<Vec<_>>();
    let check = |fields: &Fields| -> Result<()> {
        ensure!(fields.len() <= 4096, "too many fields");
        unique(fields.iter().map(|(name, _)| name.as_str()))?;
        for (_, ty) in fields {
            let mut ty = ty;
            while let Type::List(el) = ty {
                ty = el;
            }
            if let Type::Record(id) = ty {
                ensure!(ids.contains(id), "unknown record");
            }
        }
        Ok(())
    };
    let iface = derive_id(&[key, "interface"]);
    let file = derive_id(&[key, "file"]);
    let mut msg = capnp::message::Builder::new_default();
    {
        let mut cgr: code_generator_request::Builder = msg.init_root();
        let mut nodes = cgr.reborrow().init_nodes((2 + methods.len() * 2 + records.len()) as u32);
        let mut file_node = nodes.reborrow().get(0);
        file_node.set_id(file);
        file_node.set_display_name(key);
        file_node.set_file(());
        let mut nested = file_node.init_nested_nodes(1 + records.len() as u32);
        let mut main = nested.reborrow().get(0);
        main.set_name("Main");
        main.set_id(iface);
        for (i, r) in records.iter().enumerate() {
            let mut name = nested.reborrow().get(1 + i as u32);
            name.set_id(ids[i]);
            name.set_name(&r.name);
        }
        for (i, r) in records.iter().enumerate() {
            check(&r.fields)?;
            build_struct(
                nodes.reborrow().get((2 + 2 * methods.len() + i) as u32),
                ids[i],
                file,
                &format!("{key}:{}", r.name),
                &r.fields,
            );
        }
        let mut root = nodes.reborrow().get(1);
        root.set_id(iface);
        root.set_scope_id(file);
        root.set_display_name(format!("{key}:Main"));
        let mut entries = root.init_interface().init_methods(methods.len() as u32);
        for (i, m) in methods.iter().enumerate() {
            ensure!(m.ordinal as usize == i, "methods must be in contiguous ordinal order");
            let mut entry = entries.reborrow().get(i as u32);
            entry.set_code_order(m.ordinal);
            entry.set_name(&m.name);
            entry.set_param_struct_type(derive_id(&[key, &m.name, "params"]));
            entry.set_result_struct_type(derive_id(&[key, &m.name, "results"]));
        }
        for (i, m) in methods.iter().enumerate() {
            for (offset, (suffix, fields)) in
                [("params", &m.params), ("results", &m.results)].into_iter().enumerate()
            {
                check(fields)?;
                build_struct(
                    nodes.reborrow().get((2 + 2 * i + offset) as u32),
                    derive_id(&[key, &m.name, suffix]),
                    iface,
                    &format!("{key}:Main.{}${suffix}", m.name),
                    fields,
                );
            }
        }
        let mut info = cgr.init_source_info(1).get(0);
        info.set_id(iface);
        let mut docs = info.init_members(methods.len() as u32);
        for (i, m) in methods.iter().enumerate() {
            docs.reborrow().get(i as u32).set_doc_comment(&m.doc);
        }
    }
    Ok((iface, capnp::serialize::write_message_to_words(&msg)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_ids_and_validation() {
        let mut m = Method {
            ordinal: 0,
            name: "list".into(),
            doc: "Read".into(),
            params: vec![],
            results: vec![("items".into(), Type::Record(record_id("db", "Row")).list())],
        };
        let record = Record { name: "Row".into(), fields: vec![("name".into(), Type::Text)] };
        assert!(interface("db", std::slice::from_ref(&m), &[]).is_err());
        let gen =
            |m: &Method| interface("db", std::slice::from_ref(m), std::slice::from_ref(&record));
        let first = gen(&m).unwrap();
        assert_eq!(first, gen(&m).unwrap());
        m.ordinal = 1;
        assert!(gen(&m).is_err());
        let fields = (0..65).map(|n| (format!("b{n}"), Type::Bool)).collect::<Vec<_>>();
        assert_eq!(layout(&fields).data_words, 2);
    }
}
