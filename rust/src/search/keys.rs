//! Finds packets by the words of their names in the form of `names::key_of`: the same release, however its
//! name is written. Only showcases need it.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::Instant;

use super::{Filter, Place, SLICE};
use crate::App;
use crate::model::{Model, Packet};
use crate::names::{key_of, lower};

/// More bots than offer one release.
const MAX_COPIES: usize = 100;

fn hash(key: &str) -> NonZeroU32 {
    let hash = key.bytes().fold(0x811c_9dc5, |hash: u32, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    NonZeroU32::new(hash).unwrap_or(NonZeroU32::MIN)
}

impl Packet {
    fn key(&self) -> String {
        key_of(self.indexed_name().unwrap_or_default())
    }
}

/// Shows all packets that `filter` lets through, and lets others work in between.
async fn each(app: &App, filter: &Filter, mut see: impl FnMut(&mut Packet, Place)) {
    let bots = super::places_of_bots(&app.model.lock().unwrap());
    let mut next = (0, 0);
    while next.0 < bots.len() {
        {
            let mut model = app.model.lock().unwrap();
            let end = Instant::now() + SLICE;
            'slice: while let Some(&(s, c, b)) = bots.get(next.0) {
                let channel = model.servers.get_mut(s).and_then(|server| server.channels.get_mut(c));
                let bot = channel.and_then(|channel| channel.bots.get_mut(b));
                let bot = bot.filter(|bot| filter.offline || bot.common.connected);
                let packets = bot.map_or(&mut [][..], |bot| &mut bot.packets);
                for (p, packet) in packets.iter_mut().enumerate().skip(next.1) {
                    if p.is_multiple_of(32) && p != next.1 && Instant::now() > end {
                        next.1 = p;
                        break 'slice;
                    }
                    if filter.has(packet, None) {
                        let guid = packet.common.guid;
                        see(packet, (s, c, b, p, guid));
                    }
                }
                next = (next.0 + 1, 0);
                if Instant::now() > end {
                    break;
                }
            }
        }
        tokio::task::yield_now().await;
    }
}

/// The order and the name of a packet, and where it was.
type Hit = (u64, u32, Place);

/// The first ones. Another packet may have taken the place of one that was found: a grab must not get it.
fn in_order(model: &Model, mut found: Vec<Hit>, limit: usize) -> Vec<Place> {
    found.retain(|(_, name, place)| {
        super::found(model, &[*place])
            .first()
            .is_some_and(|f| f.3.indexed.name == *name)
    });
    found.sort_unstable();
    found.truncate(limit);
    found.into_iter().map(|(.., place)| place).collect()
}

/// The packets of each key.
pub async fn by_keys(app: &App, keys: &[&str], filter: &Filter) -> Vec<Vec<Place>> {
    let mut found = vec![Vec::new(); keys.len()];
    if keys.is_empty() {
        return Vec::new();
    }
    let mut wanted: HashMap<NonZeroU32, Vec<usize>> = HashMap::new();
    for (at, key) in keys.iter().enumerate() {
        wanted.entry(hash(key)).or_default().push(at);
    }
    let _searching = app.searching.lock().await;
    each(app, filter, |packet, place| {
        // made when it is first needed: it takes as long as a hundred of the others
        let key = match packet.indexed.key {
            Some(key) => key,
            None => hash(&packet.key()),
        };
        packet.indexed.key = Some(key);
        let Some(same) = wanted.get(&key) else { return };
        let key = packet.key();
        if let Some(at) = same.iter().find(|at| keys[**at] == key) {
            found[*at].push((packet.indexed.order, packet.indexed.name, place));
        }
    })
    .await;
    let model = app.model.lock().unwrap();
    found
        .into_iter()
        .map(|found| in_order(&model, found, MAX_COPIES))
        .collect()
}

/// How many packets have a key that starts so, and the first of them.
pub async fn by_key_start(app: &App, start: &str, filter: &Filter, limit: usize) -> (usize, Vec<Place>) {
    let first = start.chars().next();
    let mut found = Vec::new();
    let _searching = app.searching.lock().await;
    each(app, filter, |packet, place| {
        // a quick look first; an episode is written in more than one way
        let name = packet.indexed_name().unwrap_or_default();
        let letter = name.chars().find(|c| !c.is_ascii() || c.is_ascii_alphanumeric());
        let is_other = letter.is_some_and(|c| c.is_ascii_alphabetic() && Some(lower(c)) != first);
        if !is_other && packet.key().starts_with(start) {
            found.push((packet.indexed.order, packet.indexed.name, place));
        }
    })
    .await;
    (found.len(), in_order(&app.model.lock().unwrap(), found, limit))
}
