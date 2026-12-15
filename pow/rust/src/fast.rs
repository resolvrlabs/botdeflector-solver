//! A faster solver that gives exactly the same answers as [`crate::solve`].
//!
//! 1. It computes 16 hashes at a time.
//! 2. It skips the paths that are too far away to get back to the start in time.
//! 3. It reuses its memory, so it is fastest when one process solves many challenges.

use crate::{
    challenge_start_node, decode_challenge_token, edge_endpoints, past, validate_params, Error,
    Options, Params, PowSolution, Solution, STEPS_BETWEEN_DEADLINE_CHECKS,
};
use std::cell::RefCell;
use std::time::Instant;

/// How many hashes are computed at a time.
const LANES: usize = 16;

/// The edge index and the seed have to fit in one SHA-256 block.
const MAX_SEED_LENGTH: usize = 51;

const FAR_AWAY: u8 = u8::MAX;

type Lanes = [u32; LANES];
type Nodes = (u32, u32);

thread_local! {
    // Every thread keeps its own graph, so the memory is only requested once
    static GRAPH: RefCell<Graph> = RefCell::default();
}

/// Same as [`crate::solve_challenge_token`], but faster.
pub fn solve_challenge_token(token: &str, options: &Options) -> Result<PowSolution, Error> {
    let payload = decode_challenge_token(token)?;
    let params = Params {
        graph_seed: Some(payload.session_id),
        ..payload.params
    };
    solve(&payload.challenges, &params, options)
}

/// Same as [`crate::solve`], but faster.
pub fn solve(
    challenges: &[String],
    params: &Params,
    options: &Options,
) -> Result<PowSolution, Error> {
    if challenges.is_empty() {
        return Err(Error::InvalidParams(
            "challenges must be a non-empty array".to_owned(),
        ));
    }

    let started = Instant::now();
    let deadline = options.timeout.map(|timeout| started + timeout);
    validate_params(params)?;
    let limits = &options.limits;

    if params.nodes_bits > limits.max_nodes_bits
        || params.edges_bits > limits.max_edges_bits
        || params.cycle_length > limits.max_cycle_length
    {
        return Err(Error::Unsupported {
            nodes_bits: params.nodes_bits,
            edges_bits: params.edges_bits,
            cycle_length: params.cycle_length,
        });
    }

    let start_nodes = challenges
        .iter()
        .map(|challenge| challenge_start_node(challenge, 1 << params.nodes_bits))
        .collect::<Result<Vec<_>, _>>()?;

    let solutions = GRAPH.with_borrow_mut(|graph| {
        graph.build(params, deadline)?;

        challenges
            .iter()
            .zip(start_nodes)
            .enumerate()
            .map(|(challenge_index, (challenge, start_node))| {
                let edge_indices = graph
                    .find_cycle(params.cycle_length, start_node, deadline)?
                    .ok_or(Error::NoCycle { challenge_index })?;

                Ok(Solution {
                    challenge: challenge.clone(),
                    edge_indices,
                })
            })
            .collect::<Result<Vec<_>, Error>>()
    })?;

    Ok(PowSolution {
        solutions,
        params: params.clone(),
        elapsed: started.elapsed(),
    })
}

#[derive(Default)]
struct Graph {
    node_count: usize,
    edges: Vec<Nodes>,
    /// The links of node `n` are `links[offsets[n]..offsets[n + 1]]`, as (neighbor, edge index).
    offsets: Vec<u32>,
    links: Vec<(u32, u32)>,
    next_free: Vec<u32>,
    /// Steps from the current root, or `FAR_AWAY`. `nearby` lists the nodes that have a distance.
    distance: Vec<u8>,
    nearby: Vec<u32>,
    on_path: Vec<bool>,
}

impl Graph {
    fn build(&mut self, params: &Params, deadline: Option<Instant>) -> Result<(), Error> {
        if past(deadline) {
            return Err(Error::Deadline);
        }

        let node_count = 1usize << params.nodes_bits;
        let edge_count = 1usize << params.edges_bits;
        self.node_count = node_count;
        hash_edges(
            params.graph_seed.as_deref(),
            edge_count,
            node_count,
            &mut self.edges,
        );

        self.offsets.clear();
        self.offsets.resize(node_count + 1, 0);

        for &(first, second) in &self.edges {
            self.offsets[first as usize + 1] += 1;
            self.offsets[second as usize + 1] += 1;
        }

        for node in 0..node_count {
            self.offsets[node + 1] += self.offsets[node];
        }

        self.next_free.clear();
        self.next_free
            .extend_from_slice(&self.offsets[..node_count]);
        self.links.resize(2 * edge_count, (0, 0));

        // The order of the links decides which cycle is found first, so it must stay the same
        for (edge, &(first, second)) in self.edges.iter().enumerate() {
            for (node, neighbor) in [(first, second), (second, first)] {
                let position = &mut self.next_free[node as usize];
                self.links[*position as usize] = (neighbor, edge as u32);
                *position += 1;
            }
        }

        self.distance.clear();
        self.distance.resize(node_count, FAR_AWAY);
        self.nearby.clear();
        self.on_path.clear();
        self.on_path.resize(node_count, false);

        if past(deadline) {
            return Err(Error::Deadline);
        }

        Ok(())
    }

    /// Finds how many steps away from the root the nodes are, up to `radius`.
    fn measure_distances(&mut self, root: usize, radius: usize) {
        for &node in &self.nearby {
            self.distance[node as usize] = FAR_AWAY;
        }

        self.nearby.clear();
        self.nearby.push(root as u32);
        self.distance[root] = 0;
        let mut index = 0;

        while index < self.nearby.len() {
            let node = self.nearby[index] as usize;
            let distance = self.distance[node];
            index += 1;

            if distance as usize == radius {
                break;
            }

            for &(neighbor, _) in
                &self.links[self.offsets[node] as usize..self.offsets[node + 1] as usize]
            {
                if self.distance[neighbor as usize] == FAR_AWAY {
                    self.distance[neighbor as usize] = distance + 1;
                    self.nearby.push(neighbor);
                }
            }
        }
    }

    fn find_cycle(
        &mut self,
        cycle_length: usize,
        start_node: usize,
        deadline: Option<Instant>,
    ) -> Result<Option<Vec<u32>>, Error> {
        let radius = cycle_length / 2;
        let mut path: Vec<(usize, u32)> = Vec::with_capacity(cycle_length);
        let mut path_edges: Vec<u32> = Vec::with_capacity(cycle_length);
        let mut steps: u64 = 0;

        for offset in 0..self.node_count {
            let root = (start_node + offset) % self.node_count;
            self.measure_distances(root, radius);
            self.on_path[root] = true;
            path.push((root, self.offsets[root]));

            while let Some(&(node, position)) = path.last() {
                steps += 1;

                if steps.is_multiple_of(STEPS_BETWEEN_DEADLINE_CHECKS) && past(deadline) {
                    return Err(Error::Deadline);
                }

                let depth = path.len() - 1;

                if position >= self.offsets[node + 1] {
                    self.on_path[node] = false;
                    path.pop();
                    path_edges.pop();
                    continue;
                }

                path[depth].1 += 1;
                let (neighbor, edge) = self.links[position as usize];
                let neighbor = neighbor as usize;

                if depth > 0 && neighbor == path[depth - 1].0 {
                    continue;
                }

                let steps_left = cycle_length - depth - 1;

                // Too far away to get back to the root in time
                if steps_left <= radius && self.distance[neighbor] as usize > steps_left {
                    continue;
                }

                if self.on_path[neighbor] {
                    if neighbor == root && steps_left == 0 {
                        path_edges.push(edge);

                        for &(node, _) in &path {
                            self.on_path[node] = false;
                        }

                        return Ok(Some(path_edges));
                    }
                } else if steps_left > 0 {
                    self.on_path[neighbor] = true;
                    path.push((neighbor, self.offsets[neighbor]));
                    path_edges.push(edge);
                }
            }
        }

        Ok(None)
    }
}

/// Finds the two nodes of every edge, using the widest instructions that the CPU has.
fn hash_edges(seed: Option<&str>, edge_count: usize, node_count: usize, edges: &mut Vec<Nodes>) {
    edges.clear();
    edges.reserve(edge_count);
    let seed_bytes = seed.unwrap_or_default().as_bytes();

    if seed_bytes.len() > MAX_SEED_LENGTH || edge_count < LANES {
        edges.extend((0..edge_count).map(|edge| edge_endpoints(edge as u32, node_count, seed)));
        return;
    }

    let edge_count = edge_count as u32;
    let mask = node_count as u32 - 1;

    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl") {
            // SAFETY: the CPU supports these instructions, as checked above
            return unsafe { hash_edges_avx512(seed_bytes, edge_count, mask, edges) };
        }

        if is_x86_feature_detected!("avx2") {
            // SAFETY: the CPU supports these instructions, as checked above
            return unsafe { hash_edges_avx2(seed_bytes, edge_count, mask, edges) };
        }
    }

    hash_edges_in_lanes(seed_bytes, edge_count, mask, edges);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512vl")]
unsafe fn hash_edges_avx512(seed: &[u8], edge_count: u32, mask: u32, edges: &mut Vec<Nodes>) {
    hash_edges_in_lanes(seed, edge_count, mask, edges);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hash_edges_avx2(seed: &[u8], edge_count: u32, mask: u32, edges: &mut Vec<Nodes>) {
    hash_edges_in_lanes(seed, edge_count, mask, edges);
}

/// SHA-256 of 16 edges at a time. The compiler turns every `lanes` call into wide instructions.
#[inline(always)]
fn hash_edges_in_lanes(seed: &[u8], edge_count: u32, mask: u32, edges: &mut Vec<Nodes>) {
    let message_length = 4 + seed.len();
    let mut block = [0u8; 64];
    block[4..message_length].copy_from_slice(seed);
    block[message_length] = 0x80;
    block[56..].copy_from_slice(&(message_length as u64 * 8).to_be_bytes());

    let mut message = [[0u32; LANES]; 16];

    for (words, bytes) in message.iter_mut().zip(block.chunks_exact(4)) {
        *words = [u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]); LANES];
    }

    for first_edge in (0..edge_count).step_by(LANES) {
        // Only the first word is different: it holds the edge index
        message[0] = lanes(|lane| (first_edge + lane as u32).swap_bytes());
        let (first, second) = sha256_words(message);

        for lane in 0..LANES {
            edges.push((
                first[lane].swap_bytes() & mask,
                second[lane].swap_bytes() & mask,
            ));
        }
    }
}

/// The first and third words of the hash, the only ones the nodes are made from.
#[inline(always)]
fn sha256_words(mut words: [Lanes; 16]) -> (Lanes, Lanes) {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] =
        INITIAL_HASH.map(|word| [word; LANES]);

    for (round, constant) in ROUND_CONSTANTS.into_iter().enumerate() {
        if round >= 16 {
            let (w0, w1) = (words[round % 16], words[(round + 1) % 16]);
            let (w9, w14) = (words[(round + 9) % 16], words[(round + 14) % 16]);

            words[round % 16] = lanes(|i| {
                let s0 = w1[i].rotate_right(7) ^ w1[i].rotate_right(18) ^ (w1[i] >> 3);
                let s1 = w14[i].rotate_right(17) ^ w14[i].rotate_right(19) ^ (w14[i] >> 10);
                w0[i].wrapping_add(s0).wrapping_add(w9[i]).wrapping_add(s1)
            });
        }

        let word = words[round % 16];
        let t1 = lanes(|i| {
            let s1 = e[i].rotate_right(6) ^ e[i].rotate_right(11) ^ e[i].rotate_right(25);
            let choice = (e[i] & f[i]) ^ (!e[i] & g[i]);
            h[i].wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(constant)
                .wrapping_add(word[i])
        });
        let t2 = lanes(|i| {
            let s0 = a[i].rotate_right(2) ^ a[i].rotate_right(13) ^ a[i].rotate_right(22);
            s0.wrapping_add((a[i] & b[i]) ^ (a[i] & c[i]) ^ (b[i] & c[i]))
        });

        (h, g, f) = (g, f, e);
        e = lanes(|i| d[i].wrapping_add(t1[i]));
        (d, c, b) = (c, b, a);
        a = lanes(|i| t1[i].wrapping_add(t2[i]));
    }

    (
        lanes(|i| a[i].wrapping_add(INITIAL_HASH[0])),
        lanes(|i| c[i].wrapping_add(INITIAL_HASH[2])),
    )
}

#[inline(always)]
fn lanes(compute: impl Fn(usize) -> u32) -> Lanes {
    let mut result = [0; LANES];

    for (lane, value) in result.iter_mut().enumerate() {
        *value = compute(lane);
    }

    result
}

const INITIAL_HASH: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const ROUND_CONSTANTS: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_way_of_hashing_matches_sha256() {
        for seed in ["", "seed", "f1e1f665-d3be-4396-a669-4e57de25078b"] {
            let expected: Vec<Nodes> = (0..4096)
                .map(|edge| edge_endpoints(edge, 1 << 17, Some(seed)))
                .collect();
            let (seed, mask) = (seed.as_bytes(), (1 << 17) - 1);

            let mut edges = Vec::new();
            hash_edges_in_lanes(seed, 4096, mask, &mut edges);
            assert_eq!(edges, expected);

            #[cfg(target_arch = "x86_64")]
            {
                if is_x86_feature_detected!("avx2") {
                    edges.clear();
                    // SAFETY: the CPU supports these instructions, as checked above
                    unsafe { hash_edges_avx2(seed, 4096, mask, &mut edges) };
                    assert_eq!(edges, expected);
                }

                if is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vl") {
                    edges.clear();
                    // SAFETY: the CPU supports these instructions, as checked above
                    unsafe { hash_edges_avx512(seed, 4096, mask, &mut edges) };
                    assert_eq!(edges, expected);
                }
            }
        }
    }
}
