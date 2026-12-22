use std::collections::BTreeMap;

use overtick_types::{
    ConstructionSite, CpuInfo, Flag, ForeignSegment, MarketHistoryEntry, MarketOrder,
    MarketTransaction, ObjId, PowerCreepAccount, RoomName, RoomState, RoomStatusInfo, ServerRules,
    TerminalNetwork, UserId, UserState,
};
use smol_str::SmolStr;

use crate::{
    CHANNEL_COUNT, FrameCache, TickFrame, TickHeader, WIRE_MAGIC, WireError,
    codec::{Reader, Writer},
    room::{decode_room_cached, encode_room},
};

pub fn encode_tick_frame<'a>(
    w: &mut Writer<'_>,
    header: &TickHeader,
    loaded_segment_ids: &[u8],
    foreign_segment: Option<&ForeignSegment>,
    rooms: impl IntoIterator<Item = (&'a RoomState, bool)>,
    room_count: usize,
) {
    w.u32(WIRE_MAGIC);
    w.u32(header.time);
    w.user_id(header.user);
    w.opt(header.user_state.as_ref(), encode_user_state);
    w.u32((header.cpu.limit.max(0.0) * 1000.0).round() as u32);
    w.u32((header.cpu.tick_limit.max(0.0) * 1000.0).round() as u32);
    w.i64((header.cpu.bucket * 1000.0).round() as i64);
    w.u64(header.season12_score);
    w.u32(header.user_site_count);
    for rev in header.channel_revs {
        w.u64(rev);
    }
    w.u32(loaded_segment_ids.len() as u32);
    for &id in loaded_segment_ids {
        w.u8(id);
    }
    w.opt(foreign_segment, |w, f| {
        w.str(&f.username);
        w.u8(f.id);
        w.str(&f.data);
    });
    w.u32(room_count as u32);
    for (room, include_terrain) in rooms {
        encode_room(w, room, include_terrain);
    }
}

pub fn decode_tick_frame(
    bytes: &[u8],
    pool: &mut Vec<RoomState>,
) -> Result<(TickFrame, Vec<RoomName>), WireError> {
    decode_tick_frame_cached(bytes, pool, None)
}

pub fn decode_tick_frame_cached(
    bytes: &[u8],
    pool: &mut Vec<RoomState>,
    mut cache: Option<&mut FrameCache>,
) -> Result<(TickFrame, Vec<RoomName>), WireError> {
    let mut r = Reader::new(bytes);
    let magic = r.u32()?;
    if magic != WIRE_MAGIC {
        return Err(WireError::InvalidMagic(magic));
    }
    let time = r.u32()?;
    let user = r.user_id()?;
    let user_state = r.opt(decode_user_state)?;
    let cpu = CpuInfo {
        limit: f64::from(r.u32()?) / 1000.0,
        tick_limit: f64::from(r.u32()?) / 1000.0,
        bucket: r.i64()? as f64 / 1000.0,
    };
    let season12_score = r.u64()?;
    let user_site_count = r.u32()?;
    let mut channel_revs = [0u64; CHANNEL_COUNT];
    for rev in &mut channel_revs {
        *rev = r.u64()?;
    }
    let seg_n = r.u32()? as usize;
    let mut loaded_segment_ids =
        Vec::with_capacity(seg_n.min(overtick_types::constants::MEMORY_SEGMENT_COUNT));
    for _ in 0..seg_n {
        loaded_segment_ids.push(r.u8()?);
    }
    let foreign_segment =
        r.opt(|r| Ok(ForeignSegment { username: r.smol_str()?, id: r.u8()?, data: r.string()? }))?;
    let room_n = r.u32()? as usize;
    let mut rooms = BTreeMap::new();
    let mut missing_terrain = Vec::new();
    for _ in 0..room_n {
        let (room, has_terrain) = decode_room_cached(&mut r, pool, cache.as_deref_mut())?;
        let name = room.name;
        if rooms.insert(name, room).is_some() {
            missing_terrain.retain(|&n| n != name);
        }
        if !has_terrain {
            missing_terrain.push(name);
        }
    }
    if let Some(c) = cache {
        // Pooled rooms are taken by name: those left over are out of sight.
        pool.clear();
        if time % 64 == 0 {
            c.bodies
                .retain(|id, _| rooms.values().any(|rm| rm.creeps.iter().any(|cr| cr.id == *id)));
        }
    }
    let header =
        TickHeader { time, user, user_state, cpu, season12_score, user_site_count, channel_revs };
    Ok((TickFrame { header, loaded_segment_ids, foreign_segment, rooms }, missing_terrain))
}

fn encode_user_state(w: &mut Writer<'_>, u: &UserState) {
    w.user_id(u.id);
    w.str(&u.username);
    w.u64(u.gcl);
    w.u64(u.power);
    w.u64(u.credits_milli);
    w.i64(u.cpu_bucket_milli);
    w.u32(u.resources.len() as u32);
    for (&res, &amt) in &u.resources {
        w.resource(res);
        w.u32(amt);
    }
}

fn decode_user_state(r: &mut Reader<'_>) -> Result<UserState, WireError> {
    let id = r.user_id()?;
    let username = r.smol_str()?;
    let gcl = r.u64()?;
    let power = r.u64()?;
    let credits_milli = r.u64()?;
    let cpu_bucket_milli = r.i64()?;
    let n = r.u32()? as usize;
    let mut resources = BTreeMap::new();
    for _ in 0..n {
        resources.insert(r.resource()?, r.u32()?);
    }
    Ok(UserState { id, username, gcl, power, credits_milli, resources, cpu_bucket_milli })
}

pub fn encode_market_orders(w: &mut Writer<'_>, orders: &[MarketOrder]) {
    w.u32(orders.len() as u32);
    for o in orders {
        w.obj_id(o.id);
        w.opt_user_id(o.user);
        w.order_type(o.order_type);
        w.resource(o.resource_type);
        w.opt_room(o.room_name);
        w.u64(o.price_milli);
        w.u32(o.total_amount);
        w.u32(o.remaining_amount);
        w.u32(o.amount);
        w.bool(o.active);
        w.u32(o.created);
    }
}

pub fn decode_market_orders(bytes: &[u8]) -> Result<Vec<MarketOrder>, WireError> {
    let mut r = Reader::new(bytes);
    r.vec(|r| {
        Ok(MarketOrder {
            id: r.obj_id()?,
            user: r.opt_user_id()?,
            order_type: r.order_type()?,
            resource_type: r.resource()?,
            room_name: r.opt_room()?,
            price_milli: r.u64()?,
            total_amount: r.u32()?,
            remaining_amount: r.u32()?,
            amount: r.u32()?,
            active: r.bool()?,
            created: r.u32()?,
        })
    })
}

pub fn encode_market_history(w: &mut Writer<'_>, entries: &[MarketHistoryEntry]) {
    w.u32(entries.len() as u32);
    for e in entries {
        w.resource(e.resource_type);
        w.str(&e.date);
        w.u32(e.transactions);
        w.u64(e.volume);
        w.u64(e.avg_price_milli);
        w.u64(e.stddev_price_milli);
        w.u128(e.sum_price_milli);
        w.u128(e.sum_price_milli_sq);
    }
}

pub fn decode_market_history(bytes: &[u8]) -> Result<Vec<MarketHistoryEntry>, WireError> {
    let mut r = Reader::new(bytes);
    r.vec(|r| {
        Ok(MarketHistoryEntry {
            resource_type: r.resource()?,
            date: r.smol_str()?,
            transactions: r.u32()?,
            volume: r.u64()?,
            avg_price_milli: r.u64()?,
            stddev_price_milli: r.u64()?,
            sum_price_milli: r.u128()?,
            sum_price_milli_sq: r.u128()?,
        })
    })
}

pub fn encode_transactions(w: &mut Writer<'_>, txs: &[MarketTransaction]) {
    w.u32(txs.len() as u32);
    for t in txs {
        w.u32(t.time);
        w.opt_user_id(t.sender);
        w.opt_user_id(t.recipient);
        w.resource(t.resource_type);
        w.u32(t.amount);
        w.opt_room(t.from);
        w.opt_room(t.to);
        w.opt_obj_id(t.order_id);
        w.opt(t.order_type.as_ref(), |w, &ot| w.order_type(ot));
        w.opt(t.order_price_milli.as_ref(), |w, &p| w.u64(p));
        w.opt_str(t.description.as_deref());
        w.obj_id(t.id);
    }
}

pub fn decode_transactions(bytes: &[u8]) -> Result<Vec<MarketTransaction>, WireError> {
    let mut r = Reader::new(bytes);
    r.vec(|r| {
        Ok(MarketTransaction {
            time: r.u32()?,
            sender: r.opt_user_id()?,
            recipient: r.opt_user_id()?,
            resource_type: r.resource()?,
            amount: r.u32()?,
            from: r.opt_room()?,
            to: r.opt_room()?,
            order_id: r.opt_obj_id()?,
            order_type: r.opt(Reader::order_type)?,
            order_price_milli: r.opt(Reader::u64)?,
            description: r.opt_smol_str()?,
            id: r.obj_id()?,
        })
    })
}

pub fn encode_flags(w: &mut Writer<'_>, flags: &[Flag]) {
    w.u32(flags.len() as u32);
    for f in flags {
        w.str(&f.name);
        w.user_id(f.owner);
        w.room_name(f.room);
        w.pos(f.pos);
        w.u8(f.color.as_u8());
        w.u8(f.secondary_color.as_u8());
    }
}

pub fn decode_flags(bytes: &[u8]) -> Result<Vec<Flag>, WireError> {
    let mut r = Reader::new(bytes);
    r.vec(|r| {
        Ok(Flag {
            name: r.smol_str()?,
            owner: r.user_id()?,
            room: r.room_name()?,
            pos: r.pos()?,
            color: r.color()?,
            secondary_color: r.color()?,
        })
    })
}

pub fn encode_power_creeps(w: &mut Writer<'_>, pcs: &[PowerCreepAccount]) {
    w.u32(pcs.len() as u32);
    for pc in pcs {
        w.obj_id(pc.id);
        w.str(&pc.name);
        w.user_id(pc.owner);
        w.u8(0);
        w.u8(pc.level);
        w.u32(pc.hits_max);
        w.u32(pc.store_capacity);
        w.powers_map(&pc.powers);
        w.opt_u32(pc.spawn_cooldown_time);
        w.opt_u32(pc.delete_time);
        w.opt_room(pc.room);
    }
}

pub fn decode_power_creeps(bytes: &[u8]) -> Result<Vec<PowerCreepAccount>, WireError> {
    let mut r = Reader::new(bytes);
    r.vec(|r| {
        Ok(PowerCreepAccount {
            id: r.obj_id()?,
            name: r.smol_str()?,
            owner: r.user_id()?,
            class: r.power_class()?,
            level: r.u8()?,
            hits_max: r.u32()?,
            store_capacity: r.u32()?,
            powers: r.powers_map()?,
            spawn_cooldown_time: r.opt_u32()?,
            delete_time: r.opt_u32()?,
            room: r.opt_room()?,
        })
    })
}

pub fn encode_room_status(w: &mut Writer<'_>, map: &BTreeMap<RoomName, RoomStatusInfo>) {
    w.u32(map.len() as u32);
    for (&rn, info) in map {
        w.room_name(rn);
        w.room_status_kind(info.status);
        w.opt_u32(info.end_time);
    }
}

pub fn decode_room_status(bytes: &[u8]) -> Result<BTreeMap<RoomName, RoomStatusInfo>, WireError> {
    let mut r = Reader::new(bytes);
    let n = r.u32()? as usize;
    let mut out = BTreeMap::new();
    for _ in 0..n {
        let rn = r.room_name()?;
        let status = r.room_status_kind()?;
        let end_time = r.opt_u32()?;
        out.insert(rn, RoomStatusInfo { status, end_time });
    }
    Ok(out)
}

pub fn encode_usernames(w: &mut Writer<'_>, map: &BTreeMap<UserId, SmolStr>) {
    w.u32(map.len() as u32);
    for (&uid, name) in map {
        w.user_id(uid);
        w.str(name);
    }
}

pub fn decode_usernames(bytes: &[u8]) -> Result<BTreeMap<UserId, SmolStr>, WireError> {
    let mut r = Reader::new(bytes);
    let n = r.u32()? as usize;
    let mut out = BTreeMap::new();
    for _ in 0..n {
        let uid = r.user_id()?;
        out.insert(uid, r.smol_str()?);
    }
    Ok(out)
}

pub fn encode_my_sites(w: &mut Writer<'_>, sites: &[(RoomName, ConstructionSite)]) {
    w.u32(sites.len() as u32);
    for (rn, s) in sites {
        w.room_name(*rn);
        w.obj_id(s.id);
        w.pos(s.pos);
        w.user_id(s.owner);
        w.u8(s.structure_type.as_u8());
        w.u32(s.progress);
        w.u32(s.progress_total);
        w.opt_str(s.name.as_deref());
    }
}

pub fn encode_own_order(w: &mut Writer<'_>, ids: &[ObjId]) {
    w.u32(ids.len() as u32);
    for &id in ids {
        w.obj_id(id);
    }
}

pub fn decode_own_order(bytes: &[u8]) -> Result<Vec<ObjId>, WireError> {
    Reader::new(bytes).vec(Reader::obj_id)
}

pub fn encode_custom_resources(w: &mut Writer<'_>, names: &[SmolStr]) {
    w.u32(names.len() as u32);
    for name in names {
        w.str(name);
    }
}

pub fn decode_custom_resources(bytes: &[u8]) -> Result<Vec<SmolStr>, WireError> {
    Reader::new(bytes).vec(Reader::smol_str)
}

pub fn decode_my_sites(bytes: &[u8]) -> Result<Vec<(RoomName, ConstructionSite)>, WireError> {
    let mut r = Reader::new(bytes);
    r.vec(|r| {
        Ok((
            r.room_name()?,
            ConstructionSite {
                id: r.obj_id()?,
                pos: r.pos()?,
                owner: r.user_id()?,
                structure_type: r.structure_type()?,
                progress: r.u32()?,
                progress_total: r.u32()?,
                name: r.opt_smol_str()?,
            },
        ))
    })
}

pub fn encode_terminal_network(w: &mut Writer<'_>, net: Option<&TerminalNetwork>) {
    w.opt(net, |w, n| {
        w.i16(n.x);
        w.i16(n.y);
        w.u16(n.width);
        w.u16(n.height);
        w.u32(n.components);
        w.u32(n.ids.len() as u32);
        for &id in &n.ids {
            w.u32(id);
        }
    });
}

pub fn decode_terminal_network(bytes: &[u8]) -> Result<Option<TerminalNetwork>, WireError> {
    let mut r = Reader::new(bytes);
    r.opt(|r| {
        Ok(TerminalNetwork {
            x: r.i16()?,
            y: r.i16()?,
            width: r.u16()?,
            height: r.u16()?,
            components: r.u32()?,
            ids: r.vec(Reader::u32)?,
        })
    })
}

pub fn encode_rules(w: &mut Writer<'_>, rules: &ServerRules) {
    w.u32(rules.world_size);
    w.bool(rules.is_season12);
    w.u32(rules.controller_structures.len() as u32);
    for (&st, caps) in &rules.controller_structures {
        w.u8(st.as_u8());
        for &c in caps {
            w.u16(c);
        }
    }
}

pub fn decode_rules(bytes: &[u8]) -> Result<ServerRules, WireError> {
    let mut r = Reader::new(bytes);
    let world_size = r.u32()?;
    let is_season12 = r.bool()?;
    let n = r.u32()? as usize;
    let mut controller_structures = BTreeMap::new();
    for _ in 0..n {
        let st = r.structure_type()?;
        let mut caps = [0u16; 9];
        for c in &mut caps {
            *c = r.u16()?;
        }
        controller_structures.insert(st, caps);
    }
    Ok(ServerRules { world_size, is_season12, controller_structures })
}

pub fn encode_segments(w: &mut Writer<'_>, segments: &BTreeMap<u8, String>) {
    w.u32(segments.len() as u32);
    for (&id, data) in segments {
        w.u8(id);
        w.str(data);
    }
}

pub fn decode_segments(bytes: &[u8]) -> Result<BTreeMap<u8, String>, WireError> {
    let mut r = Reader::new(bytes);
    let n = r.u32()? as usize;
    let mut out = BTreeMap::new();
    for _ in 0..n {
        let id = r.u8()?;
        out.insert(id, r.string()?);
    }
    Ok(out)
}
