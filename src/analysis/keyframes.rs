//! Phase 3: keyframe simulation. Per path, each new content gets recipes: baseline patch
//! (retail sources only), patch from the previous content, patch from the current keyframe.
//! A content becomes the new keyframe when its keyframe patch exceeds T x file size.
//! Patches of derived files keep their retail sources in the dictionary, so they never leak
//! more retail bytes than the baseline patch does.
use anyhow::Result;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use crate::legacy::history::{Class, Item, Model};
use crate::legacy::Inputs;
use crate::legacy::retail::Entry;
use crate::legacy::derived::load as load_extra;
use crate::util::read_zip_entry;
use crate::util::read_zip_idx;
use crate::codec::zstd_size as zpatch;

#[derive(Clone, Default)]
struct Rec {
    base: usize,                  // from retail sources only (= full zstd for FAF-authored)
    prev: Option<(usize, usize)>, // (chain idx, patch size)
    key: Option<(usize, usize)>,  // from current keyframe, if different from prev
    is_key: bool,
}

struct PathRes {
    keys: Vec<(u32, u64)>,
    copy: Vec<bool>,
    recs: Vec<Vec<Rec>>, // per policy
    rev: Vec<Option<usize>>, // patch of content j from the next non-copy content (reverse hop)
}

const POLICIES: [Option<f64>; 4] = [None, Some(0.2), Some(0.3), Some(0.5)];

pub fn run(inp: &Inputs, out: &Path, level: i32, rv: &super::ReportVersions) -> Result<()> {
    let Inputs { legacy_dir: dir, baselines, roots, derived_csv, .. } = inp;
    let Model { rows, parts, id_names, .. } = inp.model(false)?;
    let manifests = crate::analysis::manifest::resolve(&rows, &parts, &id_names);
    let extra = load_extra(derived_csv)?;
    let mut by_path: HashMap<String, (String, String)> = HashMap::new();
    for l in BufReader::new(File::open(&baselines[0])?).lines() {
        let e: Entry = serde_json::from_str(&l?)?;
        if let Some(en) = &e.entry {
            by_path.entry(en.to_lowercase()).or_insert((e.file.clone(), en.clone()));
        }
    }

    let mut chains: HashMap<u32, Vec<(Item, usize)>> = HashMap::new();
    for (_, items) in &manifests {
        for (it, ri) in items {
            let l = chains.entry(it.path).or_default();
            if !l.iter().any(|(x, _)| (x.crc, x.size) == (it.crc, it.size)) {
                l.push((*it, *ri));
            }
        }
    }
    let mut work: Vec<(u32, Vec<(Item, usize)>)> = chains.into_iter().collect();
    work.sort_by_key(|(p, _)| *p);
    eprintln!("{} paths; computing recipes for {} policies (level {level}) ...", work.len(), POLICIES.len());

    let errs = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<(u32, PathRes)> = work
        .par_iter()
        .filter_map(|(pid, chain)| {
            let r: Result<PathRes> = (|| {
                let path = &id_names[*pid as usize];
                let n = chain.len();
                let mut bytes: Vec<Vec<u8>> = vec![];
                let mut dict: Vec<Vec<u8>> = vec![];
                let mut copy = vec![];
                for (it, ri) in chain {
                    copy.push(it.class == Class::Copy);
                    if it.class == Class::Copy {
                        bytes.push(vec![]);
                        dict.push(vec![]);
                        continue;
                    }
                    bytes.push(read_zip_idx(&dir.join(&rows[*ri].name), it.zidx)?);
                    let mut d = vec![];
                    if it.class == Class::Modified {
                        let (f, e) = by_path.get(path).ok_or_else(|| anyhow::anyhow!("modified {path} has no baseline entry"))?;
                        d = read_zip_entry(&roots[0].join(f), e)?;
                    }
                    for (ed, f, e) in extra.get(&(path.clone(), it.crc, it.size)).map(|v| v.as_slice()).unwrap_or(&[]) {
                        let p = roots[*ed].join(f);
                        d.extend(if e.is_empty() { std::fs::read(&p)? } else { read_zip_entry(&p, e)? });
                    }
                    dict.push(d);
                }
                let mut memo: HashMap<(Option<usize>, usize), usize> = HashMap::new();
                let mut patch = |from: Option<usize>, to: usize| -> Result<usize> {
                    if let Some(&v) = memo.get(&(from, to)) {
                        return Ok(v);
                    }
                    let mut prefix = dict[to].clone();
                    if let Some(f) = from {
                        prefix.extend_from_slice(&bytes[f]);
                    }
                    let v = zpatch(&bytes[to], if prefix.is_empty() { None } else { Some(&prefix) }, level)?;
                    memo.insert((from, to), v);
                    Ok(v)
                };
                let mut recs_all = vec![];
                for pol in POLICIES {
                    let mut recs = vec![Rec::default(); n];
                    let (mut prev, mut key): (Option<usize>, Option<usize>) = (None, None);
                    for i in 0..n {
                        if copy[i] {
                            continue;
                        }
                        let base = patch(None, i)?;
                        let pv = match prev {
                            Some(p) => Some((p, patch(Some(p), i)?)),
                            None => None,
                        };
                        let kv = match key {
                            Some(k) if Some(k) != prev => Some((k, patch(Some(k), i)?)),
                            _ => None,
                        };
                        let mut is_key = false;
                        if let Some(t) = pol {
                            let kp = match key {
                                None => base,
                                Some(k) if Some(k) == prev => pv.unwrap().1,
                                Some(_) => kv.unwrap().1,
                            };
                            if kp as f64 > t * chain[i].0.size as f64 {
                                key = Some(i);
                                is_key = true;
                            }
                        }
                        recs[i] = Rec { base, prev: pv, key: kv, is_key };
                        prev = Some(i);
                    }
                    recs_all.push(recs);
                }
                let mut rev = vec![None; n];
                let mut next: Option<usize> = None;
                for j in (0..n).rev() {
                    if copy[j] {
                        continue;
                    }
                    if let Some(x) = next {
                        rev[j] = Some(patch(Some(x), j)?);
                    }
                    next = Some(j);
                }
                Ok(PathRes { rev, keys: chain.iter().map(|(i, _)| (i.crc, i.size)).collect(), copy, recs: recs_all })
            })();
            match r {
                Ok(v) => Some((*pid, v)),
                Err(e) => {
                    errs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    eprintln!("error {}: {e:#}", id_names[*pid as usize]);
                    None
                }
            }
        })
        .collect();
    let res: HashMap<u32, PathRes> = results.into_iter().collect();
    // the cost model below needs every path; a partial result would panic or silently undercount
    let n_err = errs.load(std::sync::atomic::Ordering::Relaxed);
    if n_err > 0 {
        anyhow::bail!("{n_err} paths failed (see above); no report");
    }

    let mb = |b: usize| b as f64 / 1048576.0;
    let idx_of: Vec<HashMap<u32, (u32, u64)>> = manifests.iter().map(|(_, it)| it.iter().map(|(i, _)| (i.path, (i.crc, i.size))).collect()).collect();
    let name = |p: Option<f64>| p.map_or("none".to_string(), |t| format!("T={:.0}%", t * 100.0));

    println!("== server storage per policy (all recipes published) ==");
    println!("{:>7} {:>10} {:>10} {:>10} {:>10} {:>10}", "policy", "base MB", "prev MB", "key MB", "total MB", "keyframes");
    for (pi, pol) in POLICIES.iter().enumerate() {
        let (mut b, mut p, mut k, mut nk) = (0, 0, 0, 0);
        for r in res.values() {
            for (i, rec) in r.recs[pi].iter().enumerate() {
                if r.copy[i] {
                    continue;
                }
                b += rec.base;
                p += rec.prev.map_or(0, |x| x.1);
                k += rec.key.map_or(0, |x| x.1);
                nk += rec.is_key as usize;
            }
        }
        println!("{:>7} {:>10.0} {:>10.0} {:>10.0} {:>10.0} {:>10}", name(*pol), mb(b), mb(p), mb(k), mb(b + p + k), nk);
    }

    println!("reverse-hop patches (extra storage, all paths): {:.0} MB", mb(res.values().map(|r| r.rev.iter().flatten().sum::<usize>()).sum()));

    // download cost of A -> B (A=None: fresh) under policy pi
    let reverse_off = std::env::var("NO_REVERSE").is_ok();
    let cost = |pi: usize, a: Option<usize>, b: usize| -> usize {
        let mut dl = 0usize;
        for (it, _) in &manifests[b].1 {
            let key = (it.crc, it.size);
            let have = a.and_then(|a| idx_of[a].get(&it.path).copied());
            if have == Some(key) {
                continue;
            }
            let r = &res[&it.path];
            let bi = r.keys.iter().position(|k| *k == key).unwrap();
            if r.copy[bi] {
                continue;
            }
            let rec = &r.recs[pi][bi];
            let mut best = rec.base;
            if let Some((k, ks)) = rec.key {
                best = best.min(r.recs[pi][k].base + ks); // 2 hops: keyframe via retail/full, then patch
            }
            if let Some((p, ps)) = rec.prev {
                if r.recs[pi][p].is_key {
                    best = best.min(r.recs[pi][p].base + ps); // same 2 hops when the keyframe is the previous content
                }
            }
            if let Some(h) = have {
                let ai = r.keys.iter().position(|k| *k == h).unwrap();
                if let Some((p, ps)) = rec.prev {
                    if p == ai {
                        best = best.min(ps);
                    }
                }
                // reverse chain (client holds a newer content than the target): hops ai -> prev -> ... -> bi
                if ai > bi && !r.copy[ai] && !r.copy[bi] {
                    let mut sum = 0usize;
                    let mut ok = true;
                    for j in bi..ai {
                        if r.copy[j] {
                            continue;
                        }
                        match r.rev[j] {
                            Some(x) => sum += x,
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok && !reverse_off {
                        best = best.min(sum);
                    }
                }
                // graph path: chain of previous-version patches ai -> ... -> bi (no extra storage)
                if ai < bi && !r.copy[ai] {
                    let (mut sum, mut last, mut ok) = (0usize, ai, true);
                    for j in ai + 1..=bi {
                        if r.copy[j] {
                            continue;
                        }
                        match r.recs[pi][j].prev {
                            Some((p, ps)) if p == last => {
                                sum += ps;
                                last = j;
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        best = best.min(sum);
                    }
                }
                if let Some((k, ks)) = rec.key {
                    if k == ai {
                        best = best.min(ks);
                    }
                }
            }
            dl += best;
        }
        dl
    };
    let n = manifests.len();
    let first = manifests.iter().position(|(v, _)| *v >= rv.since).unwrap_or(0);
    let targets: Vec<u32> = rv.targets.iter().copied().chain([manifests[n - 1].0]).collect();
    let (last_n, all) = (n.saturating_sub(rv.last)..n, (first + 10).min(n)..n);
    println!("\n== client download (MB) ==");
    let head: String = targets.iter().map(|t| format!(" {:>9}", format!("fresh{t}"))).collect();
    println!("{:>7} |{head} | {:>10} {:>10} | {:>10} {:>10}", "policy", format!("1b last{}", rv.last), format!("10b last{}", rv.last), "1b all", "10b all");
    for (pi, pol) in POLICIES.iter().enumerate() {
        let fresh: String = targets.iter().map(|&t| format!(" {:>9.1}", manifests.iter().rposition(|(v, _)| *v <= t).map_or(f64::NAN, |b| mb(cost(pi, None, b))))).collect();
        let mean = |range: std::ops::Range<usize>, back: usize| super::mean_cost(range, back, |a, b| cost(pi, Some(a), b)) / 1048576.0;
        println!("{:>7} |{fresh} | {:>10.2} {:>10.2} | {:>10.2} {:>10.2}", name(*pol), mean(last_n.clone(), 1), mean(last_n.clone(), 10), mean(all.clone(), 1), mean(all.clone(), 10));
    }
    // age curves (policy 0 = baseline + previous-version patches; exe adds ~0.1-5 KB per build, ignored here)
    let dates: HashMap<u32, String> = std::fs::read_to_string(out.join("version_dates.csv")).unwrap_or_default().lines().skip(1).filter_map(|l| { let (v, d) = l.split_once(',')?; Some((v.parse().ok()?, d.to_string())) }).collect();
    let date_of = |mi: usize| -> String {
        let v = manifests[mi].0;
        (0..=60).filter_map(|d| dates.get(&(v + d))).next().cloned().unwrap_or_default()
    };
    let mut w = std::io::BufWriter::new(File::create(out.join("age_curve.csv"))?);
    writeln!(w, "version,date,versions_behind,update_to_latest_mb,replay_from_latest_mb,fresh_install_mb")?;
    let last = n - 1;
    println!("\n== age curve: client holds version V; latest = {} ({}) ==", manifests[last].0, date_of(last));
    println!("{:>7} {:>11} {:>8} | {:>12} {:>14} {:>12}", "V", "date", "behind", "update->latest", "replay of V", "fresh V");
    let mut shown = vec![];
    #[allow(clippy::needless_range_loop)] // mi is a version index used by cost(), not just for manifests[mi]
    for mi in first..n {
        let (up, rp, fr) = (mb(cost(0, Some(mi), last)), mb(cost(0, Some(last), mi)), mb(cost(0, None, mi)));
        writeln!(w, "{},{},{},{up:.2},{rp:.2},{fr:.2}", manifests[mi].0, date_of(mi), last - mi)?;
        if [1usize, 2, 3, 5, 10, 20, 30, 45, 60, 80, 100, 130].contains(&(last - mi)) { shown.push((mi, up, rp, fr)); }
    }
    for (mi, up, rp, fr) in shown {
        println!("{:>7} {:>11} {:>8} | {:>12.1} {:>14.1} {:>12.1}", manifests[mi].0, date_of(mi), last - mi, up, rp, fr);
    }
    println!("\n(prev/key recipes only usable by clients holding exactly that file; fresh = best of retail patch or keyframe 2-hop; 'all' = every version since {})", rv.since);
    println!("errors: {}", errs.load(std::sync::atomic::Ordering::Relaxed));
    let _ = out;
    let _ = std::io::stdout().flush();
    Ok(())
}
