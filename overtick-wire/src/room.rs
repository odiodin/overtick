use std::collections::BTreeMap;

use overtick_types::{
    AttackType, BodyPart, ConstructionSite, ControllerSign, Creep, Deposit, DestroyedObjectType,
    DroppedResource, Effect, EffectId, EventKind, HealType, Mineral, Nuke, ObjId, Pos, PowerCreep,
    PowerCreepTombstone, Reservation, ResourceType, RoomEvent, RoomName, RoomState, Ruin, Say,
    Source, SpawningCreep, Store, StoreCapacity, Structure, StructureData, TERRAIN_BYTES, Terrain,
    Tombstone, UserId,
};
use smallvec::SmallVec;

use crate::{
    WireError,
    codec::{Reader, Writer},
};

pub fn encode_room(w: &mut Writer<'_>, room: &RoomState, include_terrain: bool) {
    w.room_name(room.name);
    w.bool(include_terrain);
    if include_terrain {
        w.raw(room.terrain.as_bytes());
    }
    w.bool(room.power_enabled);
    encode_slice(w, &room.creeps, encode_creep);
    encode_slice(w, &room.power_creeps, encode_power_creep);
    encode_slice(w, &room.structures, encode_structure);
    w.u8(0); // road_delta_mode: none (all structures already encoded above)
    encode_slice(w, &room.sources, encode_source);
    encode_slice(w, &room.minerals, encode_mineral);
    encode_slice(w, &room.deposits, encode_deposit);
    encode_slice(w, &room.resources, encode_dropped);
    encode_slice(w, &room.tombstones, encode_tombstone);
    encode_slice(w, &room.ruins, encode_ruin);
    encode_slice(w, &room.sites, encode_site);
    encode_slice(w, &room.nukes, encode_nuke);
    encode_effects(w, &room.effects);
    encode_slice(w, &room.events, encode_event);
    encode_slice(w, &room.unknown_obstacles, |w, p| w.pos(*p));
}

#[derive(Debug, Default)]
pub struct FrameCache {
    pub static_structures: BTreeMap<RoomName, Vec<Structure>>,
    pub bodies: BTreeMap<ObjId, Vec<BodyPart>>,
    tails: BTreeMap<RoomName, StaticTail>,
}

/// The copy of a room's `static_structures` that ends its last decoded `structures`. The buffer's
/// address tells that `RoomState` from an older one handed back under the same name.
#[derive(Debug)]
struct StaticTail {
    start: usize,
    buf: usize,
}

const BODY_CACHED_TAG: u32 = u32::MAX;

pub fn decode_room(
    r: &mut Reader<'_>,
    pool: &mut Vec<RoomState>,
) -> Result<(RoomState, bool), WireError> {
    decode_room_cached(r, pool, None)
}

/// With a `cache`, a room comes back in the pooled `RoomState` of its own name, where only the
/// changed statics are written: hand rooms back to `pool` as they were decoded.
pub fn decode_room_cached(
    r: &mut Reader<'_>,
    pool: &mut Vec<RoomState>,
    mut cache: Option<&mut FrameCache>,
) -> Result<(RoomState, bool), WireError> {
    let name = r.room_name()?;
    let has_terrain = r.bool()?;
    let terrain = if has_terrain {
        let raw: [u8; TERRAIN_BYTES] =
            r.take(TERRAIN_BYTES)?.try_into().map_err(|_| WireError::UnexpectedEof)?;
        Terrain::from_bytes(raw)
    } else {
        Terrain::plain()
    };
    let (pooled, tail_start) = match cache.as_deref_mut() {
        Some(cache) => take_pooled(pool, cache, name),
        None => (pool.pop(), None),
    };
    let mut room = pooled.unwrap_or_else(|| RoomState::empty(name, Terrain::plain()));
    room.name = name;
    room.terrain = terrain;
    room.power_enabled = r.bool()?;
    {
        let mut body_cache = cache.as_deref_mut().map(|c| &mut c.bodies);
        r.fill_vec(&mut room.creeps, |r| decode_creep(r, body_cache.as_deref_mut()))?;
    }
    r.fill_vec(&mut room.power_creeps, decode_power_creep)?;
    decode_structures(r, name, cache, &mut room.structures, tail_start)?;
    r.fill_vec(&mut room.sources, decode_source)?;
    r.fill_vec(&mut room.minerals, decode_mineral)?;
    r.fill_vec(&mut room.deposits, decode_deposit)?;
    r.fill_vec(&mut room.resources, decode_dropped)?;
    r.fill_vec(&mut room.tombstones, decode_tombstone)?;
    r.fill_vec(&mut room.ruins, decode_ruin)?;
    r.fill_vec(&mut room.sites, decode_site)?;
    r.fill_vec(&mut room.nukes, decode_nuke)?;
    decode_effects(r, &mut room.effects)?;
    r.fill_vec(&mut room.events, decode_event)?;
    r.fill_vec(&mut room.unknown_obstacles, Reader::pos)?;
    room.actions.clear();
    room.npc_move.clear();
    Ok((room, has_terrain))
}

type StaticCache = BTreeMap<RoomName, Vec<Structure>>;

/// The pooled room of this name, and where its copy of the cached statics starts if it still ends
/// with one.
fn take_pooled(
    pool: &mut Vec<RoomState>,
    cache: &mut FrameCache,
    name: RoomName,
) -> (Option<RoomState>, Option<usize>) {
    let tail = cache.tails.remove(&name);
    let Some(at) = pool.iter().position(|room| room.name == name) else {
        return (None, None);
    };
    let room = pool.swap_remove(at);
    let cached = cache.static_structures.get(&name).map_or(0, Vec::len);
    let start = tail
        .filter(|t| {
            t.buf == room.structures.as_ptr().addr() && t.start + cached == room.structures.len()
        })
        .map(|t| t.start);
    (Some(room), start)
}

fn decode_structures(
    r: &mut Reader<'_>,
    name: RoomName,
    mut cache: Option<&mut FrameCache>,
    out: &mut Vec<Structure>,
    tail_start: Option<usize>,
) -> Result<(), WireError> {
    let start = if let Some(start) = tail_start {
        refill_head(r, out, start)?
    } else {
        r.fill_vec(out, decode_structure)?;
        out.len()
    };
    let statics = cache.as_deref_mut().map(|c| &mut c.static_structures);
    decode_static_structures(r, name, statics, out, start, tail_start.is_some())?;
    if let Some(cache) = cache {
        cache.tails.insert(name, StaticTail { start, buf: out.as_ptr().addr() });
    }
    Ok(())
}

/// Replaces `out[..start]` with the slice on the wire and returns its length.
fn refill_head(
    r: &mut Reader<'_>,
    out: &mut Vec<Structure>,
    start: usize,
) -> Result<usize, WireError> {
    let n = r.u32()? as usize;
    for slot in out.iter_mut().take(n.min(start)) {
        *slot = decode_structure(r)?;
    }
    if n < start {
        out.drain(n..start);
    } else if n > start {
        let mut added = Vec::new();
        for _ in start..n {
            added.push(decode_structure(r)?);
        }
        out.splice(start..start, added);
    }
    Ok(n)
}

/// Roads and other rarely changing structures arrive whole (modes 1 and 3) or as patches to what
/// the cache kept from a frame before (modes 2 and 4). `in_place`: `out[start..]` is the cache's
/// copy already.
fn decode_static_structures(
    r: &mut Reader<'_>,
    name: RoomName,
    cache: Option<&mut StaticCache>,
    out: &mut Vec<Structure>,
    start: usize,
    in_place: bool,
) -> Result<(), WireError> {
    match r.u8()? {
        0 => out.truncate(start),
        1 => decode_fresh_statics(r, name, cache, out, start, decode_bare_road)?,
        2 => {
            let patch_n = r.u32()?;
            let roads = cached_statics(cache, name, 2)?;
            let copy = copied_statics(roads, out, start, in_place);
            for _ in 0..patch_n {
                let idx = r.u16()? as usize;
                let hits = r.u32()?;
                for side in [&mut *roads, &mut *copy] {
                    if let Some(st) = side.get_mut(idx) {
                        st.hits = hits;
                    }
                }
            }
        }
        3 => decode_fresh_statics(r, name, cache, out, start, decode_structure)?,
        4 => {
            let ext_bulk = r.u8()?;
            let patch_n = r.u32()?;
            let statics = cached_statics(cache, name, 4)?;
            let copy = copied_statics(statics, out, start, in_place);
            fill_extensions(statics, ext_bulk)?;
            fill_extensions(copy, ext_bulk)?;
            for _ in 0..patch_n {
                patch_static(r, [&mut *statics, &mut *copy])?;
            }
        }
        v => return Err(WireError::InvalidTag("road_delta_mode", u32::from(v))),
    }
    Ok(())
}

fn decode_fresh_statics(
    r: &mut Reader<'_>,
    name: RoomName,
    cache: Option<&mut StaticCache>,
    out: &mut Vec<Structure>,
    start: usize,
    decode: fn(&mut Reader<'_>) -> Result<Structure, WireError>,
) -> Result<(), WireError> {
    let n = r.u32()? as usize;
    let mut statics = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        statics.push(decode(r)?);
    }
    copied_statics(&statics, out, start, false);
    if let Some(cache) = cache {
        cache.insert(name, statics);
    }
    Ok(())
}

fn cached_statics(
    cache: Option<&mut StaticCache>,
    name: RoomName,
    mode: u32,
) -> Result<&mut Vec<Structure>, WireError> {
    cache.and_then(|c| c.get_mut(&name)).ok_or(WireError::InvalidTag("road_delta_cache", mode))
}

/// `out[start..]` as a copy of `statics`: written now unless it is one already.
fn copied_statics<'a>(
    statics: &[Structure],
    out: &'a mut Vec<Structure>,
    start: usize,
    in_place: bool,
) -> &'a mut [Structure] {
    if !in_place {
        out.truncate(start);
        out.extend_from_slice(statics);
    }
    &mut out[start..]
}

fn energy_store(capacity: u32, energy: u32) -> Store {
    let mut store = Store::with_resource_capacity(ResourceType::Energy, capacity);
    if energy > 0 {
        store.add_unchecked(ResourceType::Energy, energy);
    }
    store
}

/// `ext_bulk` 1 fills every powered extension, 2 empties them all.
fn fill_extensions(statics: &mut [Structure], ext_bulk: u8) -> Result<(), WireError> {
    let full = match ext_bulk {
        0 => return Ok(()),
        1 => true,
        2 => false,
        v => return Err(WireError::InvalidTag("ext_bulk", u32::from(v))),
    };
    for st in statics.iter_mut().filter(|st| matches!(st.data, StructureData::Extension) && !st.off)
    {
        let cap = st.store.capacity_for(ResourceType::Energy).unwrap_or(0);
        st.store = energy_store(cap, if full { cap } else { 0 });
    }
    Ok(())
}

fn patch_static(r: &mut Reader<'_>, sides: [&mut [Structure]; 2]) -> Result<(), WireError> {
    let idx = r.u16()? as usize;
    let flags = r.u8()?;
    let hits = if flags & 1 != 0 { Some(r.u32()?) } else { None };
    let is_public = if flags & 2 != 0 { Some(r.u8()? != 0) } else { None };
    let energy = if flags & 4 != 0 { Some(r.u32()?) } else { None };
    for st in sides.into_iter().filter_map(|side| side.get_mut(idx)) {
        if let Some(h) = hits {
            st.hits = h;
        }
        if let (Some(p), StructureData::Rampart { is_public, .. }) = (is_public, &mut st.data) {
            *is_public = p;
        }
        if let Some(e) = energy {
            st.store = energy_store(st.store.capacity_for(ResourceType::Energy).unwrap_or(0), e);
        }
    }
    Ok(())
}

fn encode_slice<T>(w: &mut Writer<'_>, xs: &[T], mut f: impl FnMut(&mut Writer<'_>, &T)) {
    w.u32(xs.len() as u32);
    for x in xs {
        f(w, x);
    }
}

fn encode_say(w: &mut Writer<'_>, s: &Say) {
    w.str(&s.message);
    w.bool(s.is_public);
}

fn decode_say(r: &mut Reader<'_>) -> Result<Say, WireError> {
    Ok(Say { message: r.smol_str()?, is_public: r.bool()? })
}

fn encode_creep(w: &mut Writer<'_>, c: &Creep) {
    w.obj_id(c.id);
    w.str(&c.name);
    w.user_id(c.owner);
    w.pos(c.pos);
    w.u32(c.hits);
    w.u32(c.hits_max);
    w.u32(c.fatigue);
    w.opt_u32(c.age_time);
    w.bool(c.spawning);
    w.u32(c.body.len() as u32);
    for p in &c.body {
        w.u8(p.kind.as_u8());
        w.u8(p.hits);
        w.opt(p.boost.as_ref(), |w, &b| w.resource(b));
    }
    w.store(&c.store);
    w.opt(c.say.as_ref(), encode_say);
    w.opt_obj_id(c.stronghold_id);
    w.opt_user_id(c.user_summoned);
}

fn decode_creep(
    r: &mut Reader<'_>,
    body_cache: Option<&mut BTreeMap<ObjId, Vec<BodyPart>>>,
) -> Result<Creep, WireError> {
    let id = r.obj_id()?;
    let name = r.smol_str()?;
    let owner = r.user_id()?;
    let pos = r.pos()?;
    let hits = r.u32()?;
    let hits_max = r.u32()?;
    let fatigue = r.u32()?;
    let age_time = r.opt_u32()?;
    let spawning = r.bool()?;
    let body_len = r.u32()?;
    let body = if body_len == BODY_CACHED_TAG {
        let Some(cached) = body_cache.and_then(|c| c.get(&id)) else {
            return Err(WireError::InvalidTag("creep_body_cache", 0));
        };
        cached.clone()
    } else {
        let n = body_len as usize;
        let mut parts = Vec::with_capacity(n.min(overtick_types::constants::MAX_CREEP_SIZE));
        for _ in 0..n {
            parts.push(BodyPart {
                kind: r.body_part()?,
                hits: r.u8()?,
                boost: r.opt(Reader::resource)?,
            });
        }
        if let Some(cache) = body_cache {
            cache.insert(id, parts.clone());
        }
        parts
    };
    let store = r.store()?;
    let say = r.opt(decode_say)?;
    let stronghold_id = r.opt_obj_id()?;
    let user_summoned = r.opt_user_id()?;
    Ok(Creep {
        id,
        name,
        owner,
        pos,
        body,
        hits,
        hits_max,
        fatigue,
        age_time,
        spawning,
        store,
        say,
        stronghold_id,
        user_summoned,
    })
}

fn encode_power_creep(w: &mut Writer<'_>, pc: &PowerCreep) {
    w.obj_id(pc.id);
    w.str(&pc.name);
    w.user_id(pc.owner);
    w.u8(0);
    w.pos(pc.pos);
    w.u8(pc.level);
    w.u32(pc.hits);
    w.u32(pc.hits_max);
    w.u32(pc.age_time);
    w.store(&pc.store);
    w.powers_map(&pc.powers);
    w.opt(pc.say.as_ref(), encode_say);
}

fn decode_power_creep(r: &mut Reader<'_>) -> Result<PowerCreep, WireError> {
    Ok(PowerCreep {
        id: r.obj_id()?,
        name: r.smol_str()?,
        owner: r.user_id()?,
        class: r.power_class()?,
        pos: r.pos()?,
        level: r.u8()?,
        hits: r.u32()?,
        hits_max: r.u32()?,
        age_time: r.u32()?,
        store: r.store()?,
        powers: r.powers_map()?,
        say: r.opt(decode_say)?,
    })
}

fn encode_spawning(w: &mut Writer<'_>, sp: &SpawningCreep) {
    w.str(&sp.name);
    w.u32(sp.need_time);
    w.u32(sp.spawn_time);
    w.u8(sp.directions.len() as u8);
    for &d in &sp.directions {
        w.u8(d.as_u8());
    }
}

fn decode_spawning(r: &mut Reader<'_>) -> Result<SpawningCreep, WireError> {
    let name = r.smol_str()?;
    let need_time = r.u32()?;
    let spawn_time = r.u32()?;
    let n = r.u8()? as usize;
    let mut directions = SmallVec::with_capacity(n.min(8));
    for _ in 0..n {
        directions.push(r.direction()?);
    }
    Ok(SpawningCreep { name, need_time, spawn_time, directions })
}

const ST_HDR_FULL: u8 = 0x00;
const ST_HDR_BARE_ROAD: u8 = 0x80;
const ST_HDR_BARE_WALL: u8 = 0x81;
const ST_HDR_EXT: u8 = 0x82;

fn is_empty_general_zero(s: &Store) -> bool {
    s.iter().next().is_none() && *s.capacity_mode() == StoreCapacity::General(0)
}

fn encode_structure(w: &mut Writer<'_>, s: &Structure) {
    if s.owner.is_none() && !s.off && is_empty_general_zero(&s.store) {
        match s.data {
            StructureData::Road { next_decay_time: 0 } => {
                w.u8(ST_HDR_BARE_ROAD);
                w.obj_id(s.id);
                w.pos(s.pos);
                w.u32(s.hits);
                w.u32(s.hits_max);
                return;
            }
            StructureData::ConstructedWall { decay_time: None, newbie_wall: false } => {
                w.u8(ST_HDR_BARE_WALL);
                w.obj_id(s.id);
                w.pos(s.pos);
                w.u32(s.hits);
                w.u32(s.hits_max);
                return;
            }
            _ => {}
        }
    }
    if let (Some(owner), StructureData::Extension) = (s.owner, &s.data)
        && let StoreCapacity::PerResource(per) = s.store.capacity_mode()
        && per.len() == 1
        && per[0].0 == ResourceType::Energy
        && s.store.iter().all(|(r, _)| r == ResourceType::Energy)
    {
        w.u8(ST_HDR_EXT);
        w.obj_id(s.id);
        w.pos(s.pos);
        w.user_id(owner);
        w.u32(s.hits);
        w.u32(s.hits_max);
        w.bool(s.off);
        w.u32(s.store.amount(ResourceType::Energy));
        w.u32(per[0].1);
        return;
    }
    w.u8(ST_HDR_FULL);
    w.obj_id(s.id);
    w.pos(s.pos);
    w.opt_user_id(s.owner);
    w.u32(s.hits);
    w.u32(s.hits_max);
    w.bool(s.off);
    w.store(&s.store);
    w.u8(s.structure_type().as_u8());
    encode_structure_data(w, &s.data);
}

fn encode_structure_data(w: &mut Writer<'_>, data: &StructureData) {
    match data {
        StructureData::Spawn { name, spawning } => {
            w.str(name);
            w.opt(spawning.as_ref(), encode_spawning);
        }
        StructureData::Road { next_decay_time } | StructureData::Container { next_decay_time } => {
            w.u32(*next_decay_time)
        }
        StructureData::ConstructedWall { decay_time, newbie_wall } => {
            w.opt_u32(*decay_time);
            w.bool(*newbie_wall);
        }
        StructureData::Rampart { is_public, next_decay_time } => {
            w.bool(*is_public);
            w.u32(*next_decay_time);
        }
        StructureData::Controller { .. } => encode_controller_data(w, data),
        StructureData::Link { cooldown } | StructureData::Extractor { cooldown } => {
            w.u16(*cooldown);
        }
        StructureData::Lab { cooldown_time }
        | StructureData::Terminal { cooldown_time }
        | StructureData::Nuker { cooldown_time } => w.u32(*cooldown_time),
        _ => encode_structure_data_extra(w, data),
    }
}

fn encode_controller_data(w: &mut Writer<'_>, data: &StructureData) {
    if let StructureData::Controller {
        level,
        progress,
        downgrade_time,
        safe_mode,
        safe_mode_available,
        safe_mode_cooldown,
        upgrade_blocked,
        reservation,
        sign,
    } = data
    {
        w.u8(*level);
        w.u32(*progress);
        w.opt_u32(*downgrade_time);
        w.opt_u32(*safe_mode);
        w.u16(*safe_mode_available);
        w.opt_u32(*safe_mode_cooldown);
        w.opt_u32(*upgrade_blocked);
        w.opt(reservation.as_ref(), |w, res| {
            w.user_id(res.user);
            w.u32(res.end_time);
        });
        w.opt(sign.as_ref(), |w, sg| {
            w.user_id(sg.user);
            w.str(&sg.text);
            w.u32(sg.time);
            w.u64(sg.datetime_ms);
        });
    }
}

fn encode_structure_data_extra(w: &mut Writer<'_>, data: &StructureData) {
    match data {
        StructureData::Factory { level, cooldown_time } => {
            w.u8(*level);
            w.u32(*cooldown_time);
        }
        StructureData::KeeperLair { next_spawn_time } => w.opt_u32(*next_spawn_time),
        StructureData::InvaderCore {
            level,
            deploy_time,
            template_name,
            deposit_type,
            spawning,
            stronghold_id,
            next_expand_time,
        } => {
            w.u8(*level);
            w.opt_u32(*deploy_time);
            w.opt_str(template_name.as_deref());
            w.opt(deposit_type.as_ref(), |w, &d| w.resource(d));
            w.opt(spawning.as_ref(), encode_spawning);
            w.opt_obj_id(*stronghold_id);
            w.opt_u32(*next_expand_time);
        }
        StructureData::PowerBank { decay_time } => w.u32(*decay_time),
        StructureData::Portal { destination_room, destination_pos, decay_time, unstable_time } => {
            w.room_name(*destination_room);
            w.pos(*destination_pos);
            w.opt_u32(*decay_time);
            w.opt_u32(*unstable_time);
        }
        StructureData::TerminalNode { active } => w.bool(*active),
        StructureData::Spawn { .. }
        | StructureData::Extension
        | StructureData::Road { .. }
        | StructureData::ConstructedWall { .. }
        | StructureData::Rampart { .. }
        | StructureData::Controller { .. }
        | StructureData::Tower
        | StructureData::Link { .. }
        | StructureData::Storage
        | StructureData::Container { .. }
        | StructureData::Lab { .. }
        | StructureData::Terminal { .. }
        | StructureData::Observer
        | StructureData::Extractor { .. }
        | StructureData::PowerSpawn
        | StructureData::Nuker { .. } => {}
    }
}

#[inline]
fn decode_id_pos(b: &[u8]) -> Result<(ObjId, Pos), WireError> {
    let id = ObjId::from_u96_words([
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
    ]);
    let idx = u16::from_le_bytes([b[12], b[13]]);
    let pos = Pos::from_index(idx).ok_or(WireError::InvalidTag("pos", u32::from(idx)))?;
    Ok((id, pos))
}

#[inline]
fn decode_bare_structure(r: &mut Reader<'_>, data: StructureData) -> Result<Structure, WireError> {
    let b = r.take(22)?;
    let (id, pos) = decode_id_pos(b)?;
    let hits = u32::from_le_bytes([b[14], b[15], b[16], b[17]]);
    let hits_max = u32::from_le_bytes([b[18], b[19], b[20], b[21]]);
    Ok(Structure {
        id,
        pos,
        owner: None,
        hits,
        hits_max,
        store: Store::with_general_capacity(0),
        off: false,
        data,
    })
}

#[inline]
fn decode_bare_road(r: &mut Reader<'_>) -> Result<Structure, WireError> {
    decode_bare_structure(r, StructureData::Road { next_decay_time: 0 })
}

fn decode_structure(r: &mut Reader<'_>) -> Result<Structure, WireError> {
    let hdr = r.u8()?;
    if hdr == ST_HDR_BARE_ROAD || hdr == ST_HDR_BARE_WALL {
        let data = if hdr == ST_HDR_BARE_ROAD {
            StructureData::Road { next_decay_time: 0 }
        } else {
            StructureData::ConstructedWall { decay_time: None, newbie_wall: false }
        };
        return decode_bare_structure(r, data);
    }
    if hdr == ST_HDR_EXT {
        let b = r.take(39)?;
        let (id, pos) = decode_id_pos(b)?;
        let owner =
            UserId(u64::from_le_bytes([b[14], b[15], b[16], b[17], b[18], b[19], b[20], b[21]]));
        let hits = u32::from_le_bytes([b[22], b[23], b[24], b[25]]);
        let hits_max = u32::from_le_bytes([b[26], b[27], b[28], b[29]]);
        let off = b[30] != 0;
        let energy = u32::from_le_bytes([b[31], b[32], b[33], b[34]]);
        let cap = u32::from_le_bytes([b[35], b[36], b[37], b[38]]);
        let mut store = Store::with_resource_capacity(ResourceType::Energy, cap);
        if energy > 0 {
            store.add_unchecked(ResourceType::Energy, energy);
        }
        return Ok(Structure {
            id,
            pos,
            owner: Some(owner),
            hits,
            hits_max,
            store,
            off,
            data: StructureData::Extension,
        });
    }
    if hdr != ST_HDR_FULL {
        return Err(WireError::InvalidTag("structure_hdr", u32::from(hdr)));
    }
    let id = r.obj_id()?;
    let pos = r.pos()?;
    let owner = r.opt_user_id()?;
    let hits = r.u32()?;
    let hits_max = r.u32()?;
    let off = r.bool()?;
    let store = r.store()?;
    let stype = r.structure_type()?;
    let data = decode_structure_data(r, stype)?;
    Ok(Structure { id, pos, owner, hits, hits_max, store, off, data })
}

fn decode_structure_data(
    r: &mut Reader<'_>,
    stype: overtick_types::StructureType,
) -> Result<StructureData, WireError> {
    use overtick_types::StructureType as S;
    Ok(match stype {
        S::Spawn => StructureData::Spawn { name: r.smol_str()?, spawning: r.opt(decode_spawning)? },
        S::Extension => StructureData::Extension,
        S::Road => StructureData::Road { next_decay_time: r.u32()? },
        S::ConstructedWall => {
            StructureData::ConstructedWall { decay_time: r.opt_u32()?, newbie_wall: r.bool()? }
        }
        S::Rampart => StructureData::Rampart { is_public: r.bool()?, next_decay_time: r.u32()? },
        S::Controller => decode_controller_data(r)?,
        S::Tower => StructureData::Tower,
        S::Link => StructureData::Link { cooldown: r.u16()? },
        S::Storage => StructureData::Storage,
        S::Container => StructureData::Container { next_decay_time: r.u32()? },
        other => decode_structure_data_extra(r, other)?,
    })
}

fn decode_controller_data(r: &mut Reader<'_>) -> Result<StructureData, WireError> {
    Ok(StructureData::Controller {
        level: r.u8()?,
        progress: r.u32()?,
        downgrade_time: r.opt_u32()?,
        safe_mode: r.opt_u32()?,
        safe_mode_available: r.u16()?,
        safe_mode_cooldown: r.opt_u32()?,
        upgrade_blocked: r.opt_u32()?,
        reservation: r.opt(|r| Ok(Reservation { user: r.user_id()?, end_time: r.u32()? }))?,
        sign: r.opt(|r| {
            Ok(ControllerSign {
                user: r.user_id()?,
                text: r.smol_str()?,
                time: r.u32()?,
                datetime_ms: r.u64()?,
            })
        })?,
    })
}

fn decode_structure_data_extra(
    r: &mut Reader<'_>,
    stype: overtick_types::StructureType,
) -> Result<StructureData, WireError> {
    use overtick_types::StructureType as S;
    Ok(match stype {
        S::Lab => StructureData::Lab { cooldown_time: r.u32()? },
        S::Terminal => StructureData::Terminal { cooldown_time: r.u32()? },
        S::Observer => StructureData::Observer,
        S::Extractor => StructureData::Extractor { cooldown: r.u16()? },
        S::PowerSpawn => StructureData::PowerSpawn,
        S::Nuker => StructureData::Nuker { cooldown_time: r.u32()? },
        S::Factory => StructureData::Factory { level: r.u8()?, cooldown_time: r.u32()? },
        S::KeeperLair => StructureData::KeeperLair { next_spawn_time: r.opt_u32()? },
        S::InvaderCore => StructureData::InvaderCore {
            level: r.u8()?,
            deploy_time: r.opt_u32()?,
            template_name: r.opt_smol_str()?,
            deposit_type: r.opt(Reader::resource)?,
            spawning: r.opt(decode_spawning)?,
            stronghold_id: r.opt_obj_id()?,
            next_expand_time: r.opt_u32()?,
        },
        S::PowerBank => StructureData::PowerBank { decay_time: r.u32()? },
        S::Portal => StructureData::Portal {
            destination_room: r.room_name()?,
            destination_pos: r.pos()?,
            decay_time: r.opt_u32()?,
            unstable_time: r.opt_u32()?,
        },
        S::TerminalNode => StructureData::TerminalNode { active: r.bool()? },
        other => return Err(WireError::InvalidTag("structure_type", u32::from(other.as_u8()))),
    })
}

fn encode_source(w: &mut Writer<'_>, s: &Source) {
    w.obj_id(s.id);
    w.pos(s.pos);
    w.u32(s.energy);
    w.u32(s.energy_capacity);
    w.opt_u32(s.next_regeneration_time);
    w.u32(s.invader_harvested);
}

fn decode_source(r: &mut Reader<'_>) -> Result<Source, WireError> {
    Ok(Source {
        id: r.obj_id()?,
        pos: r.pos()?,
        energy: r.u32()?,
        energy_capacity: r.u32()?,
        next_regeneration_time: r.opt_u32()?,
        invader_harvested: r.u32()?,
    })
}

fn encode_mineral(w: &mut Writer<'_>, m: &Mineral) {
    w.obj_id(m.id);
    w.pos(m.pos);
    w.resource(m.mineral_type);
    w.u32(m.amount);
    w.u8(m.density);
    w.opt_u32(m.next_regeneration_time);
}

fn decode_mineral(r: &mut Reader<'_>) -> Result<Mineral, WireError> {
    Ok(Mineral {
        id: r.obj_id()?,
        pos: r.pos()?,
        mineral_type: r.resource()?,
        amount: r.u32()?,
        density: r.u8()?,
        next_regeneration_time: r.opt_u32()?,
    })
}

fn encode_deposit(w: &mut Writer<'_>, d: &Deposit) {
    w.obj_id(d.id);
    w.pos(d.pos);
    w.resource(d.deposit_type);
    w.u32(d.harvested);
    w.u32(d.cooldown_time);
    w.u32(d.decay_time);
}

fn decode_deposit(r: &mut Reader<'_>) -> Result<Deposit, WireError> {
    Ok(Deposit {
        id: r.obj_id()?,
        pos: r.pos()?,
        deposit_type: r.resource()?,
        harvested: r.u32()?,
        cooldown_time: r.u32()?,
        decay_time: r.u32()?,
    })
}

fn encode_dropped(w: &mut Writer<'_>, p: &DroppedResource) {
    w.obj_id(p.id);
    w.pos(p.pos);
    w.resource(p.resource_type);
    w.u32(p.amount);
}

fn decode_dropped(r: &mut Reader<'_>) -> Result<DroppedResource, WireError> {
    Ok(DroppedResource {
        id: r.obj_id()?,
        pos: r.pos()?,
        resource_type: r.resource()?,
        amount: r.u32()?,
    })
}

fn encode_tombstone(w: &mut Writer<'_>, t: &Tombstone) {
    w.obj_id(t.id);
    w.pos(t.pos);
    w.obj_id(t.creep_id);
    w.str(&t.creep_name);
    w.user_id(t.creep_owner);
    w.u32(t.creep_body.len() as u32);
    for &p in &t.creep_body {
        w.u8(p.as_u8());
    }
    w.opt_i32(t.creep_ticks_to_live);
    w.opt_str(t.creep_saying.as_deref());
    w.opt(t.power_creep.as_ref(), |w, pc| {
        w.u8(0);
        w.u8(pc.level);
        w.powers_map(&pc.powers);
    });
    w.u32(t.death_time);
    w.u32(t.decay_time);
    w.store(&t.store);
}

fn decode_tombstone(r: &mut Reader<'_>) -> Result<Tombstone, WireError> {
    Ok(Tombstone {
        id: r.obj_id()?,
        pos: r.pos()?,
        creep_id: r.obj_id()?,
        creep_name: r.smol_str()?,
        creep_owner: r.user_id()?,
        creep_body: r.vec(Reader::body_part)?,
        creep_ticks_to_live: r.opt_i32()?,
        creep_saying: r.opt_smol_str()?,
        power_creep: r.opt(|r| {
            Ok(PowerCreepTombstone {
                class: r.power_class()?,
                level: r.u8()?,
                powers: r.powers_map()?,
            })
        })?,
        death_time: r.u32()?,
        decay_time: r.u32()?,
        store: r.store()?,
    })
}

fn encode_ruin(w: &mut Writer<'_>, rn: &Ruin) {
    w.obj_id(rn.id);
    w.pos(rn.pos);
    w.obj_id(rn.structure_id);
    w.u8(rn.structure_type.as_u8());
    w.opt_user_id(rn.structure_owner);
    w.u32(rn.structure_hits_max);
    w.u32(rn.destroy_time);
    w.u32(rn.decay_time);
    w.store(&rn.store);
}

fn decode_ruin(r: &mut Reader<'_>) -> Result<Ruin, WireError> {
    Ok(Ruin {
        id: r.obj_id()?,
        pos: r.pos()?,
        structure_id: r.obj_id()?,
        structure_type: r.structure_type()?,
        structure_owner: r.opt_user_id()?,
        structure_hits_max: r.u32()?,
        destroy_time: r.u32()?,
        decay_time: r.u32()?,
        store: r.store()?,
    })
}

fn encode_site(w: &mut Writer<'_>, s: &ConstructionSite) {
    w.obj_id(s.id);
    w.pos(s.pos);
    w.user_id(s.owner);
    w.u8(s.structure_type.as_u8());
    w.u32(s.progress);
    w.u32(s.progress_total);
    w.opt_str(s.name.as_deref());
}

fn decode_site(r: &mut Reader<'_>) -> Result<ConstructionSite, WireError> {
    Ok(ConstructionSite {
        id: r.obj_id()?,
        pos: r.pos()?,
        owner: r.user_id()?,
        structure_type: r.structure_type()?,
        progress: r.u32()?,
        progress_total: r.u32()?,
        name: r.opt_smol_str()?,
    })
}

fn encode_nuke(w: &mut Writer<'_>, n: &Nuke) {
    w.obj_id(n.id);
    w.pos(n.pos);
    w.room_name(n.launch_room);
    w.u32(n.land_time);
}

fn decode_nuke(r: &mut Reader<'_>) -> Result<Nuke, WireError> {
    Ok(Nuke { id: r.obj_id()?, pos: r.pos()?, launch_room: r.room_name()?, land_time: r.u32()? })
}

fn encode_effects(
    w: &mut Writer<'_>,
    map: &std::collections::BTreeMap<overtick_types::ObjId, SmallVec<[Effect; 2]>>,
) {
    w.u32(map.len() as u32);
    for (&id, list) in map {
        w.obj_id(id);
        w.u32(list.len() as u32);
        for e in list {
            w.u16(e.id.0);
            w.u8(e.level);
            w.u32(e.end_time);
        }
    }
}

fn decode_effects(
    r: &mut Reader<'_>,
    out: &mut std::collections::BTreeMap<overtick_types::ObjId, SmallVec<[Effect; 2]>>,
) -> Result<(), WireError> {
    out.clear();
    let n = r.u32()? as usize;
    for _ in 0..n {
        let id = r.obj_id()?;
        let m = r.u32()? as usize;
        let mut list = SmallVec::with_capacity(m.min(16));
        for _ in 0..m {
            list.push(Effect { id: EffectId(r.u16()?), level: r.u8()?, end_time: r.u32()? });
        }
        out.insert(id, list);
    }
    Ok(())
}

fn encode_event(w: &mut Writer<'_>, e: &RoomEvent) {
    w.obj_id(e.object_id);
    w.u8(e.kind.event_id());
    match e.kind {
        EventKind::Attack { target_id, damage, attack_type } => {
            w.obj_id(target_id);
            w.u32(damage);
            w.u8(attack_type as u8);
        }
        EventKind::ObjectDestroyed { object_type } => match object_type {
            DestroyedObjectType::Creep => w.u8(0),
            DestroyedObjectType::Structure(st) => {
                w.u8(1);
                w.u8(st.as_u8());
            }
        },
        EventKind::AttackController => {}
        EventKind::Build { target_id, amount, structure_type, pos, incomplete } => {
            w.obj_id(target_id);
            w.u32(amount);
            w.u8(structure_type.as_u8());
            w.pos(pos);
            w.bool(incomplete);
        }
        EventKind::Harvest { target_id, amount } => {
            w.obj_id(target_id);
            w.u32(amount);
        }
        EventKind::Heal { target_id, amount, heal_type } => {
            w.obj_id(target_id);
            w.u32(amount);
            w.u8(heal_type as u8);
        }
        _ => encode_event_extra(w, &e.kind),
    }
}

fn encode_event_extra(w: &mut Writer<'_>, kind: &EventKind) {
    match *kind {
        EventKind::Repair { target_id, amount, energy_spent } => {
            w.obj_id(target_id);
            w.u32(amount);
            w.u32(energy_spent);
        }
        EventKind::ReserveController { amount } => w.u32(amount),
        EventKind::UpgradeController { amount, energy_spent } => {
            w.u32(amount);
            w.u32(energy_spent);
        }
        EventKind::Exit { room, pos } => {
            w.room_name(room);
            w.pos(pos);
        }
        EventKind::Power { power, target_id } => {
            w.u16(power as u16);
            w.opt_obj_id(target_id);
        }
        EventKind::Transfer { target_id, resource_type, amount } => {
            w.obj_id(target_id);
            w.resource(resource_type);
            w.u32(amount);
        }
        _ => {}
    }
}

fn decode_event(r: &mut Reader<'_>) -> Result<RoomEvent, WireError> {
    let object_id = r.obj_id()?;
    let tag = r.u8()?;
    let kind = if tag <= 6 { decode_event_low(r, tag)? } else { decode_event_high(r, tag)? };
    Ok(RoomEvent { object_id, kind })
}

fn decode_event_low(r: &mut Reader<'_>, tag: u8) -> Result<EventKind, WireError> {
    Ok(match tag {
        1 => {
            let target_id = r.obj_id()?;
            let damage = r.u32()?;
            let at = r.u8()?;
            let attack_type = AttackType::ALL
                .get((at as usize).wrapping_sub(1))
                .copied()
                .ok_or(WireError::InvalidTag("attack_type", u32::from(at)))?;
            EventKind::Attack { target_id, damage, attack_type }
        }
        2 => {
            let object_type = match r.u8()? {
                0 => DestroyedObjectType::Creep,
                1 => DestroyedObjectType::Structure(r.structure_type()?),
                v => return Err(WireError::InvalidTag("destroyed", u32::from(v))),
            };
            EventKind::ObjectDestroyed { object_type }
        }
        3 => EventKind::AttackController,
        4 => EventKind::Build {
            target_id: r.obj_id()?,
            amount: r.u32()?,
            structure_type: r.structure_type()?,
            pos: r.pos()?,
            incomplete: r.bool()?,
        },
        5 => EventKind::Harvest { target_id: r.obj_id()?, amount: r.u32()? },
        6 => {
            let target_id = r.obj_id()?;
            let amount = r.u32()?;
            let ht = r.u8()?;
            let heal_type = HealType::ALL
                .get((ht as usize).wrapping_sub(1))
                .copied()
                .ok_or(WireError::InvalidTag("heal_type", u32::from(ht)))?;
            EventKind::Heal { target_id, amount, heal_type }
        }
        _ => return Err(WireError::InvalidTag("event", u32::from(tag))),
    })
}

fn decode_event_high(r: &mut Reader<'_>, tag: u8) -> Result<EventKind, WireError> {
    Ok(match tag {
        7 => EventKind::Repair { target_id: r.obj_id()?, amount: r.u32()?, energy_spent: r.u32()? },
        8 => EventKind::ReserveController { amount: r.u32()? },
        9 => EventKind::UpgradeController { amount: r.u32()?, energy_spent: r.u32()? },
        10 => EventKind::Exit { room: r.room_name()?, pos: r.pos()? },
        11 => EventKind::Power { power: r.power_id()?, target_id: r.opt_obj_id()? },
        12 => EventKind::Transfer {
            target_id: r.obj_id()?,
            resource_type: r.resource()?,
            amount: r.u32()?,
        },
        _ => return Err(WireError::InvalidTag("event", u32::from(tag))),
    })
}

#[cfg(test)]
mod tests {
    use overtick_types::CpuInfo;

    use super::*;
    use crate::{
        CHANNEL_COUNT, TickHeader,
        frame::{decode_tick_frame_cached, encode_tick_frame},
    };

    fn write_room_with_tail(name: RoomName, tail: impl FnOnce(&mut Writer<'_>)) -> Vec<u8> {
        write_room(name, &[], tail)
    }

    fn write_room(
        name: RoomName,
        dynamic: &[Structure],
        tail: impl FnOnce(&mut Writer<'_>),
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut w = Writer::new(&mut buf);
        w.room_name(name);
        w.bool(false);
        w.bool(false);
        w.u32(0);
        w.u32(0);
        encode_slice(&mut w, dynamic, encode_structure);
        tail(&mut w);
        for _ in 0..11 {
            w.u32(0);
        }
        buf
    }

    #[test]
    fn static_cache_mode_3_and_4_patches_and_bulk_extensions() {
        let name: RoomName = "E1N1".parse().unwrap();
        let mut ext_store = Store::with_resource_capacity(ResourceType::Energy, 200);
        ext_store.add_unchecked(ResourceType::Energy, 50);
        let mut off_store = Store::with_resource_capacity(ResourceType::Energy, 200);
        off_store.add_unchecked(ResourceType::Energy, 10);
        let statics = vec![
            Structure {
                id: ObjId::from_u64(1),
                pos: Pos::new(5, 5).unwrap(),
                owner: None,
                hits: 5000,
                hits_max: 5000,
                store: Store::with_general_capacity(0),
                off: false,
                data: StructureData::Road { next_decay_time: 0 },
            },
            Structure {
                id: ObjId::from_u64(2),
                pos: Pos::new(6, 5).unwrap(),
                owner: Some(UserId(1)),
                hits: 100_000,
                hits_max: 1_000_000,
                store: Store::with_general_capacity(0),
                off: false,
                data: StructureData::Rampart { is_public: false, next_decay_time: 0 },
            },
            Structure {
                id: ObjId::from_u64(3),
                pos: Pos::new(7, 5).unwrap(),
                owner: Some(UserId(1)),
                hits: 1000,
                hits_max: 1000,
                store: ext_store,
                off: false,
                data: StructureData::Extension,
            },
            Structure {
                id: ObjId::from_u64(4),
                pos: Pos::new(8, 5).unwrap(),
                owner: Some(UserId(1)),
                hits: 1000,
                hits_max: 1000,
                store: off_store,
                off: true,
                data: StructureData::Extension,
            },
        ];

        let mut cache = FrameCache::default();
        let mut pool = Vec::new();

        let bad = write_room_with_tail(name, |w| {
            w.u8(4);
            w.u8(0);
            w.u32(0);
        });
        assert!(matches!(
            decode_room_cached(&mut Reader::new(&bad), &mut pool, Some(&mut cache)),
            Err(WireError::InvalidTag("road_delta_cache", 4))
        ));

        let snap = write_room_with_tail(name, |w| {
            w.u8(3);
            encode_slice(w, &statics, encode_structure);
        });
        let (r0, _) =
            decode_room_cached(&mut Reader::new(&snap), &mut pool, Some(&mut cache)).unwrap();
        assert_eq!(r0.structures, statics);

        let bad_bulk = write_room_with_tail(name, |w| {
            w.u8(4);
            w.u8(3);
            w.u32(0);
        });
        assert!(matches!(
            decode_room_cached(&mut Reader::new(&bad_bulk), &mut pool, Some(&mut cache)),
            Err(WireError::InvalidTag("ext_bulk", 3))
        ));

        let d1 = write_room_with_tail(name, |w| {
            w.u8(4);
            w.u8(1);
            w.u32(2);
            w.u16(0);
            w.u8(1);
            w.u32(4900);
            w.u16(1);
            w.u8(3);
            w.u32(99_700);
            w.u8(1);
        });
        let (r1, _) =
            decode_room_cached(&mut Reader::new(&d1), &mut pool, Some(&mut cache)).unwrap();
        assert_eq!(r1.structures[0].hits, 4900);
        assert_eq!(r1.structures[1].hits, 99_700);
        assert_eq!(
            r1.structures[1].data,
            StructureData::Rampart { is_public: true, next_decay_time: 0 }
        );
        assert_eq!(r1.structures[2].store.amount(ResourceType::Energy), 200);
        assert_eq!(r1.structures[3].store.amount(ResourceType::Energy), 10);

        let d2 = write_room_with_tail(name, |w| {
            w.u8(4);
            w.u8(2);
            w.u32(1);
            w.u16(2);
            w.u8(5);
            w.u32(900);
            w.u32(125);
        });
        let (r2, _) =
            decode_room_cached(&mut Reader::new(&d2), &mut pool, Some(&mut cache)).unwrap();
        assert_eq!(r2.structures[2].hits, 900);
        assert_eq!(r2.structures[2].store.amount(ResourceType::Energy), 125);
        assert_eq!(r2.structures[3].store.amount(ResourceType::Energy), 10);
    }

    fn structure(id: u64, hits: u32, data: StructureData) -> Structure {
        let energy = matches!(data, StructureData::Extension);
        Structure {
            id: ObjId::from_u64(id),
            pos: Pos::new((id % 50) as u8, (id / 50 % 50) as u8).unwrap(),
            owner: energy.then_some(UserId(1)),
            hits,
            hits_max: 5000,
            store: if energy { energy_store(200, 50) } else { Store::with_general_capacity(0) },
            off: false,
            data,
        }
    }

    fn roads(ids: std::ops::Range<u64>) -> Vec<Structure> {
        ids.map(|id| structure(id, 5000, StructureData::Road { next_decay_time: 0 })).collect()
    }

    fn walls(ids: std::ops::Range<u64>) -> Vec<Structure> {
        let wall = StructureData::ConstructedWall { decay_time: None, newbie_wall: false };
        ids.map(|id| structure(id, 9, wall.clone())).collect()
    }

    fn fresh_roads(w: &mut Writer<'_>, roads: &[Structure]) {
        w.u8(1);
        encode_slice(w, roads, |w, s| {
            w.obj_id(s.id);
            w.pos(s.pos);
            w.u32(s.hits);
            w.u32(s.hits_max);
        });
    }

    fn road_hits(w: &mut Writer<'_>, patches: &[(u16, u32)]) {
        w.u8(2);
        encode_slice(w, patches, |w, &(idx, hits)| {
            w.u16(idx);
            w.u32(hits);
        });
    }

    #[derive(Default)]
    struct Decoder {
        cache: FrameCache,
        pool: Vec<RoomState>,
    }

    impl Decoder {
        fn room(&mut self, bytes: &[u8]) -> Result<RoomState, WireError> {
            decode_room_cached(&mut Reader::new(bytes), &mut self.pool, Some(&mut self.cache))
                .map(|(room, _)| room)
        }
    }

    #[test]
    fn a_pooled_room_keeps_its_statics_and_takes_only_the_patches() {
        const MARK: u32 = 77;
        let name: RoomName = "E3N3".parse().unwrap();
        let mut d = Decoder::default();
        let mut want = roads(100..104);
        let mut room = d.room(&write_room(name, &walls(1..4), |w| fresh_roads(w, &want))).unwrap();
        assert_eq!(room.structures, [walls(1..4), want.clone()].concat());

        // The mark is ours alone: it is gone if the statics are written again.
        room.structures[6].hits_max = MARK;
        want[3].hits_max = MARK;
        for (hits, dynamic) in [(40, 1..4), (30, 1..9), (20, 1..2), (10, 1..1), (5, 1..3)] {
            d.pool.push(room);
            // Index 4 is past the statics.
            let patches = [(1, hits), (4, 1)];
            let bytes = write_room(name, &walls(dynamic.clone()), |w| road_hits(w, &patches));
            room = d.room(&bytes).unwrap();
            want[1].hits = hits;
            assert_eq!(room.structures, [walls(dynamic), want.clone()].concat());
        }

        // Not handed back, the statics come from the cache.
        want[3].hits_max = 5000;
        let bytes = write_room(name, &walls(1..3), |w| road_hits(w, &[(0, 3)]));
        room = d.room(&bytes).unwrap();
        want[0].hits = 3;
        assert_eq!(room.structures, [walls(1..3), want].concat());

        d.pool.push(room);
        let bytes = write_room(name, &walls(1..3), |w| fresh_roads(w, &roads(200..202)));
        room = d.room(&bytes).unwrap();
        assert_eq!(room.structures, [walls(1..3), roads(200..202)].concat());

        d.pool.push(room);
        room = d.room(&write_room(name, &walls(1..2), |w| w.u8(0))).unwrap();
        assert_eq!(room.structures, walls(1..2));
        d.pool.push(room);
        room = d.room(&write_room(name, &walls(1..2), |w| road_hits(w, &[]))).unwrap();
        assert_eq!(room.structures, [walls(1..2), roads(200..202)].concat());
    }

    #[test]
    fn only_the_last_decoded_room_of_the_name_is_patched_in_place() {
        let name: RoomName = "E3N3".parse().unwrap();
        let other: RoomName = "E4N4".parse().unwrap();
        let mut d = Decoder::default();
        let old = d.room(&write_room(name, &[], |w| fresh_roads(w, &roads(0..3)))).unwrap();
        let new = d.room(&write_room(name, &[], |w| road_hits(w, &[(0, 50)]))).unwrap();
        let elsewhere = d.room(&write_room(other, &[], |w| fresh_roads(w, &roads(9..12)))).unwrap();
        d.pool.extend([elsewhere, old, new]);
        let room = d.room(&write_room(name, &[], |w| road_hits(w, &[(1, 60)]))).unwrap();
        assert_eq!(room.structures.iter().map(|s| s.hits).collect::<Vec<_>>(), [50, 60, 5000]);
        let mut kept: Vec<_> = d.pool.iter().map(|room| room.name).collect();
        kept.sort_unstable();
        assert_eq!(kept, [name.min(other), name.max(other)]);

        let mut bare = d.pool;
        let unseen: RoomName = "E5N5".parse().unwrap();
        let bytes = write_room(unseen, &walls(1..2), |w| w.u8(0));
        let (room, _) = decode_room(&mut Reader::new(&bytes), &mut bare).unwrap();
        assert_eq!((room.structures, bare.len()), (walls(1..2), 1));
    }

    #[test]
    fn a_frame_keeps_only_its_own_rooms_and_a_room_seen_again_is_whole() {
        let names: [RoomName; 2] = ["E1N1", "E1S1"].map(|n| n.parse().unwrap());
        let mut d = Decoder::default();
        let mut frame = |rooms: &[Vec<u8>], cached: bool| {
            let header = TickHeader {
                time: 1,
                user: UserId(1),
                user_state: None,
                cpu: CpuInfo::default(),
                season12_score: 0,
                user_site_count: 0,
                channel_revs: [0; CHANNEL_COUNT],
            };
            let mut bytes = Vec::new();
            encode_tick_frame(&mut Writer::new(&mut bytes), &header, &[], None, [], rooms.len());
            bytes.extend(rooms.concat());
            let cache = cached.then_some(&mut d.cache);
            let (frame, _) = decode_tick_frame_cached(&bytes, &mut d.pool, cache).unwrap();
            let left = d.pool.len();
            let structures: Vec<_> = frame.rooms.values().map(|r| r.structures.clone()).collect();
            d.pool.extend(frame.rooms.into_values());
            (structures, left)
        };
        let fresh = names.map(|name| write_room(name, &[], |w| fresh_roads(w, &roads(1..4))));
        assert_eq!(frame(&fresh, true).0, [roads(1..4), roads(1..4)]);
        let same = names.map(|name| write_room(name, &walls(9..10), |w| road_hits(w, &[])));
        let whole = [walls(9..10), roads(1..4)].concat();
        assert_eq!(frame(&same[1..], true), (vec![whole.clone()], 0));
        assert_eq!(frame(&same, true), (vec![whole.clone(), whole], 0));
        let bare = write_room(names[0], &[], |w| w.u8(0));
        assert_eq!(frame(&[bare], false), (vec![vec![]], 1));
    }

    struct Rnd(u32);

    impl Rnd {
        fn below(&mut self, n: u32) -> u32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) % n
        }
    }

    fn write_any_statics(w: &mut Writer<'_>, rnd: &mut Rnd) {
        match rnd.below(10) {
            0 => w.u8(0),
            1 => fresh_roads(w, &roads(100..100 + u64::from(rnd.below(6)))),
            2 => {
                w.u8(3);
                encode_slice(w, &any_mixed_statics(rnd), encode_structure);
            }
            3..=6 => {
                let patches: Vec<_> =
                    (0..rnd.below(4)).map(|_| (rnd.below(8) as u16, rnd.below(5000))).collect();
                road_hits(w, &patches);
            }
            _ => write_any_mixed_patches(w, rnd),
        }
    }

    fn any_mixed_statics(rnd: &mut Rnd) -> Vec<Structure> {
        let shut = StructureData::Rampart { is_public: false, next_decay_time: 0 };
        let mut statics = roads(100..100 + u64::from(rnd.below(3)));
        for id in 200..200 + u64::from(rnd.below(3)) {
            statics.push(structure(id, 1, shut.clone()));
            statics.push(structure(id + 50, 1000, StructureData::Extension));
        }
        statics
    }

    fn write_any_mixed_patches(w: &mut Writer<'_>, rnd: &mut Rnd) {
        w.u8(4);
        w.u8([0, 0, 1, 2, 3][rnd.below(5) as usize]);
        let n = rnd.below(4);
        w.u32(n);
        for _ in 0..n {
            let flags = rnd.below(8) as u8;
            w.u16(rnd.below(8) as u16);
            w.u8(flags);
            if flags & 1 != 0 {
                w.u32(rnd.below(5000));
            }
            if flags & 2 != 0 {
                w.u8(rnd.below(2) as u8);
            }
            if flags & 4 != 0 {
                w.u32(rnd.below(200));
            }
        }
    }

    /// Pooled rooms against the same bytes decoded with nothing to reuse, over random frames, some
    /// cut short and some rooms never handed back.
    #[test]
    fn pooled_and_copied_statics_agree_on_any_run_of_frames() {
        let mut rnd = Rnd(7);
        let names: [RoomName; 3] = ["E1N1", "E1S1", "W2N1"].map(|n| n.parse().unwrap());
        let (mut pooled, mut copied) = (Decoder::default(), Decoder::default());
        let (mut decoded, mut refused) = (0, 0);
        for _ in 0..20_000 {
            let name = names[rnd.below(3) as usize];
            let from = u64::from(rnd.below(4));
            let dynamic = walls(from..from + u64::from(rnd.below(6)));
            let mut bytes = write_room(name, &dynamic, |w| write_any_statics(w, &mut rnd));
            if rnd.below(8) == 0 {
                bytes.truncate(rnd.below(bytes.len() as u32) as usize);
            }
            copied.pool.clear();
            let got = pooled.room(&bytes);
            assert_eq!(got, copied.room(&bytes));
            decoded += u32::from(got.is_ok());
            refused += u32::from(got.is_err());
            pooled.pool.extend(got.ok().filter(|_| rnd.below(8) != 0));
        }
        assert!(decoded > 10_000 && refused > 1_000, "{decoded} {refused}");
    }

    #[test]
    fn creep_body_cache_reuses_and_rejects_missing_entry() {
        let name: RoomName = "E2N2".parse().unwrap();
        let creep = Creep {
            id: ObjId::from_u64(42),
            name: "m1".into(),
            owner: UserId(1),
            pos: Pos::new(10, 10).unwrap(),
            body: vec![
                BodyPart { kind: overtick_types::BodyPartType::Work, hits: 100, boost: None },
                BodyPart {
                    kind: overtick_types::BodyPartType::Move,
                    hits: 100,
                    boost: Some(ResourceType::ZynthiumOxide),
                },
            ],
            hits: 200,
            hits_max: 200,
            fatigue: 0,
            age_time: Some(1500),
            spawning: false,
            store: Store::with_general_capacity(0),
            say: None,
            stronghold_id: None,
            user_summoned: None,
        };
        let write_room_with_creep = |cached_body: bool| {
            let mut buf = Vec::new();
            let mut w = Writer::new(&mut buf);
            w.room_name(name);
            w.bool(false);
            w.bool(false);
            w.u32(1);
            if cached_body {
                w.obj_id(creep.id);
                w.str(&creep.name);
                w.user_id(creep.owner);
                w.pos(creep.pos);
                w.u32(creep.hits);
                w.u32(creep.hits_max);
                w.u32(creep.fatigue);
                w.opt_u32(creep.age_time);
                w.bool(creep.spawning);
                w.u32(BODY_CACHED_TAG);
                w.store(&creep.store);
                w.u8(0);
                w.u8(0);
                w.u8(0);
            } else {
                encode_creep(&mut w, &creep);
            }
            w.u32(0);
            w.u32(0);
            w.u8(0);
            for _ in 0..11 {
                w.u32(0);
            }
            buf
        };

        let mut cache = FrameCache::default();
        let mut pool = Vec::new();
        let cached_bytes = write_room_with_creep(true);
        assert!(matches!(
            decode_room_cached(&mut Reader::new(&cached_bytes), &mut pool, Some(&mut cache)),
            Err(WireError::InvalidTag("creep_body_cache", 0))
        ));

        let full_bytes = write_room_with_creep(false);
        let (r0, _) =
            decode_room_cached(&mut Reader::new(&full_bytes), &mut pool, Some(&mut cache)).unwrap();
        assert_eq!(r0.creeps[0].body, creep.body);

        let (r1, _) =
            decode_room_cached(&mut Reader::new(&cached_bytes), &mut pool, Some(&mut cache))
                .unwrap();
        assert_eq!(r1.creeps[0].body, creep.body);
    }
}
