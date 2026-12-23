//! Tunnel references: `my-tunnel` or `my-tunnel.usw2`.

use vstd::prelude::*;
use vstd::slice::slice_subrange;

verus! {

/// Lowercase ASCII letters and digits.
pub open spec fn alphanumeric(b: u8) -> bool {
    0x61 <= b <= 0x7a || 0x30 <= b <= 0x39
}

/// 3 to 60 lowercase letters, digits and `-`, neither starting nor ending with `-`
/// (a conservative reading of the service's `TunnelConstraints`).
pub open spec fn tunnel_id(id: Seq<u8>) -> bool {
    &&& 3 <= id.len() <= 60
    &&& forall|i: int| 0 <= i < id.len() ==> alphanumeric(#[trigger] id[i]) || id[i] == 0x2d
    &&& id[0] != 0x2d
    &&& id.last() != 0x2d
}

/// 2 to 12 lowercase letters and digits, such as `usw2` or `euw`.
pub open spec fn cluster_id(id: Seq<u8>) -> bool {
    &&& 2 <= id.len() <= 12
    &&& forall|i: int| 0 <= i < id.len() ==> alphanumeric(#[trigger] id[i])
}

fn is_alphanumeric(b: u8) -> (r: bool)
    ensures
        r == alphanumeric(b),
{
    (b >= 0x61 && b <= 0x7a) || (b >= 0x30 && b <= 0x39)
}

pub fn valid_tunnel_id(id: &[u8]) -> (r: bool)
    ensures
        r == tunnel_id(id@),
{
    if id.len() < 3 || id.len() > 60 || id[0] == 0x2d || id[id.len() - 1] == 0x2d {
        return false;
    }
    let mut i: usize = 0;
    while i < id.len()
        invariant
            i <= id.len(),
            forall|j: int| 0 <= j < i ==> alphanumeric(#[trigger] id@[j]) || id@[j] == 0x2d,
        decreases id.len() - i,
    {
        if !is_alphanumeric(id[i]) && id[i] != 0x2d {
            return false;
        }
        i += 1;
    }
    true
}

pub fn valid_cluster_id(id: &[u8]) -> (r: bool)
    ensures
        r == cluster_id(id@),
{
    if id.len() < 2 || id.len() > 12 {
        return false;
    }
    let mut i: usize = 0;
    while i < id.len()
        invariant
            i <= id.len(),
            forall|j: int| 0 <= j < i ==> alphanumeric(#[trigger] id@[j]),
        decreases id.len() - i,
    {
        if !is_alphanumeric(id[i]) {
            return false;
        }
        i += 1;
    }
    true
}

/// How a reference is written.
pub open spec fn written(id: Seq<u8>, cluster: Option<Seq<u8>>) -> Seq<u8> {
    match cluster {
        Some(cluster) => id + seq![0x2eu8] + cluster,
        None => id,
    }
}

pub open spec fn valid(id: Seq<u8>, cluster: Option<Seq<u8>>) -> bool {
    tunnel_id(id) && (cluster is Some ==> cluster_id(cluster->0))
}

/// Where a reference splits, or what is wrong with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parsed {
    /// A tunnel ID alone.
    Id,
    /// A tunnel ID, a dot at this byte, and a cluster ID.
    IdAndCluster(usize),
    /// The tunnel ID, which ends at this byte, is not valid.
    BadId(usize),
    /// The cluster ID, which follows the dot at this byte, is not valid.
    BadCluster(usize),
}

/// Reads a reference: it succeeds exactly for the text of a valid one, with the parts it was
/// written from.
pub fn parse(text: &[u8]) -> (r: Parsed)
    ensures
        match r {
            Parsed::Id => valid(text@, None),
            Parsed::IdAndCluster(dot) => dot < text.len() && {
                let (id, cluster) = (text@.take(dot as int), text@.skip(dot + 1));
                valid(id, Some(cluster)) && text@ == written(id, Some(cluster))
            },
            Parsed::BadId(end) => end <= text.len(),
            Parsed::BadCluster(dot) => dot < text.len(),
        },
        r is BadId || r is BadCluster ==> forall|id: Seq<u8>, cluster: Option<Seq<u8>>|
            valid(id, cluster) ==> text@ != #[trigger] written(id, cluster),
{
    let mut dot: usize = 0;
    while dot < text.len() && text[dot] != 0x2e
        invariant
            dot <= text.len(),
            forall|j: int| 0 <= j < dot ==> #[trigger] text@[j] != 0x2e,
        decreases text.len() - dot,
    {
        dot += 1;
    }
    let id = slice_subrange(text, 0, dot);
    assert(id@ =~= text@.take(dot as int));
    let good_id = valid_tunnel_id(id);
    let good_cluster = dot == text.len() || valid_cluster_id(
        slice_subrange(text, dot + 1, text.len()),
    );
    proof {
        assert forall|i: Seq<u8>, c: Option<Seq<u8>>| valid(i, c) && text@ == #[trigger] written(
            i,
            c,
        ) implies good_id && good_cluster by {
            lemma_split(text@, dot as int, i, c);
        }
        if dot < text.len() {
            assert(text@.subrange(dot + 1, text.len() as int) =~= text@.skip(dot + 1));
            assert(text@ =~= written(text@.take(dot as int), Some(text@.skip(dot + 1))));
        } else {
            assert(id@ =~= text@);
        }
    }
    if !good_id {
        Parsed::BadId(dot)
    } else if !good_cluster {
        Parsed::BadCluster(dot)
    } else if dot == text.len() {
        Parsed::Id
    } else {
        Parsed::IdAndCluster(dot)
    }
}

/// The first dot of a written reference ends its tunnel ID.
proof fn lemma_split(text: Seq<u8>, dot: int, id: Seq<u8>, cluster: Option<Seq<u8>>)
    requires
        valid(id, cluster),
        text == written(id, cluster),
        0 <= dot <= text.len(),
        forall|j: int| 0 <= j < dot ==> #[trigger] text[j] != 0x2e,
        dot < text.len() ==> text[dot] == 0x2e,
    ensures
        dot == id.len(),
        id == text.take(dot),
        cluster is Some <==> dot < text.len(),
        cluster is Some ==> cluster->0 == text.skip(dot + 1),
{
    assert(forall|j: int| 0 <= j < id.len() ==> text[j] == #[trigger] id[j]);
    if dot < id.len() {
        assert(id[dot] == 0x2e);
    }
    if cluster is Some {
        assert(text[id.len() as int] == 0x2e);
        assert(text.skip(id.len() as int + 1) =~= cluster->0);
    }
    assert(text.take(id.len() as int) =~= id);
}

/// Two valid references are written the same only if they are the same.
pub proof fn lemma_written_once(
    a: Seq<u8>,
    a_cluster: Option<Seq<u8>>,
    b: Seq<u8>,
    b_cluster: Option<Seq<u8>>,
)
    requires
        valid(a, a_cluster),
        valid(b, b_cluster),
        written(a, a_cluster) == written(b, b_cluster),
    ensures
        a == b,
        a_cluster == b_cluster,
{
    let text = written(a, a_cluster);
    assert(forall|j: int| 0 <= j < a.len() ==> text[j] == #[trigger] a[j]);
    let dot = a.len() as int;
    assert forall|j: int| 0 <= j < dot implies #[trigger] text[j] != 0x2e by {
        assert(alphanumeric(a[j]) || a[j] == 0x2d);
    }
    lemma_split(text, dot, a, a_cluster);
    lemma_split(text, dot, b, b_cluster);
}

/// Neither part can hold a character that means something in a URL, so a valid reference
/// stays inside the one path segment or host label it is put in.
pub proof fn lemma_safe_in_a_url(id: Seq<u8>, cluster: Option<Seq<u8>>, i: int)
    requires
        valid(id, cluster),
        0 <= i < written(id, cluster).len(),
    ensures
        ({
            let b = written(id, cluster)[i];
            alphanumeric(b) || b == 0x2d || (b == 0x2e && i == id.len())
        }),
{
    if i < id.len() {
        assert(alphanumeric(id[i]) || id[i] == 0x2d);
    } else if i > id.len() {
        assert(alphanumeric(cluster->0[i - id.len() - 1]));
    }
}

} // verus!
