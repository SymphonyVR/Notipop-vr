#!/usr/bin/env python3
"""Offline hybrid signing helper for Notipop-VR (Ed25519 + NIST FIPS 205 SLH-DSA-SHA2-128s).

Security invariants:
- Private keys are NEVER printed to stdout or stderr.
- Refuses to create or read private keys inside the repository working tree.
- Encrypts private keys at rest with passphrase-derived Scrypt + AES-256-GCM (via `cryptography`)
  when a passphrase is supplied (default interactive hidden prompt via `getpass`).
- Produces:
    * Ed25519 detached signature: 64 raw bytes (RFC 8032).
    * SLH-DSA-SHA2-128s detached signature: 7856 raw bytes (FIPS 205 pure mode, ctx = b"").
"""

from __future__ import annotations

import argparse
import getpass
import hashlib
import hmac
import os
import secrets
import struct
from pathlib import Path

from cryptography.exceptions import InvalidTag
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.scrypt import Scrypt

# --- FIPS 205 Table 2 parameters: SLH-DSA-SHA2-128s (NIST Security Category 1) ---
N = 16
H = 63
D = 7
HP = 9
A = 12
K = 14
LG_W = 4
W = 16
LEN1 = 32
LEN2 = 3
LEN = LEN1 + LEN2  # 35
M_DIGEST = 30
MD_LEN = 21
IDX_TREE_LEN = 7
IDX_LEAF_LEN = 2
SK_BYTES = 4 * N  # 64
PK_BYTES = 2 * N  # 32
SIG_BYTES = N + K * (1 + A) * N + D * (LEN + HP) * N  # 7856

ADRS_WOTS_HASH = 0
ADRS_WOTS_PK = 1
ADRS_TREE = 2
ADRS_FORS_TREE = 3
ADRS_FORS_ROOTS = 4
ADRS_WOTS_PRF = 5
ADRS_FORS_PRF = 6

SLH_MAGIC = b"NPSLH1\x00\x00"  # encrypted envelope header (magic[8] || salt[16] || nonce[12] || ct)
SLH_RAW_MAGIC = b"NPSLHR\x00\x00"  # unencrypted envelope (only when --no-passphrase explicitly given)
PAD_SEED = b"\x00" * (64 - N)


class AdrsC:
    """22-byte compressed SHA-2 ADRS (FIPS 205 §11.2.1)."""

    __slots__ = ("b",)

    def __init__(self, init: bytes | bytearray | None = None) -> None:
        self.b = bytearray(init) if init is not None else bytearray(22)

    def copy(self) -> AdrsC:
        return AdrsC(self.b)

    def set_layer(self, layer: int) -> None:
        self.b[0] = layer

    def set_tree(self, tree: int) -> None:
        struct.pack_into(">Q", self.b, 1, tree)

    def set_type_and_clear(self, ty: int) -> None:
        self.b[9] = ty
        self.b[10:22] = b"\x00" * 12

    def get_key_pair(self) -> int:
        return struct.unpack_from(">I", self.b, 10)[0]

    def set_key_pair(self, kp: int) -> None:
        struct.pack_into(">I", self.b, 10, kp)

    def set_chain_or_height(self, val: int) -> None:
        struct.pack_into(">I", self.b, 14, val)

    def set_hash_or_index(self, val: int) -> None:
        struct.pack_into(">I", self.b, 18, val)


def _trunc_n(data: bytes) -> bytes:
    return data[:N]


def _seed_sha(pk_seed: bytes):
    h = hashlib.sha256()
    h.update(pk_seed)
    h.update(PAD_SEED)
    return h


def _f(base, adrs: AdrsC, msg: bytes) -> bytes:
    h = base.copy()
    h.update(adrs.b)
    h.update(msg)
    return _trunc_n(h.digest())


def _h(base, adrs: AdrsC, left: bytes, right: bytes) -> bytes:
    h = base.copy()
    h.update(adrs.b)
    h.update(left)
    h.update(right)
    return _trunc_n(h.digest())


def _t_l(base, adrs: AdrsC, parts: list[bytes]) -> bytes:
    h = base.copy()
    h.update(adrs.b)
    for p in parts:
        h.update(p)
    return _trunc_n(h.digest())


def _prf(base, sk_seed: bytes, adrs: AdrsC) -> bytes:
    h = base.copy()
    h.update(adrs.b)
    h.update(sk_seed)
    return _trunc_n(h.digest())


def _prf_msg(sk_prf: bytes, opt_rand: bytes, m_prime: bytes) -> bytes:
    return _trunc_n(hmac.new(sk_prf, opt_rand + m_prime, hashlib.sha256).digest())


def _h_msg(r: bytes, pk_seed: bytes, pk_root: bytes, m_prime: bytes) -> bytes:
    inner = hashlib.sha256(r + pk_seed + pk_root + m_prime).digest()
    # MGF1-SHA-256 with m=30 fits in a single counter=0 block.
    return hashlib.sha256(r + pk_seed + inner + b"\x00\x00\x00\x00").digest()[:M_DIGEST]


def _base_2b(x: bytes, b: int, out_len: int) -> list[int]:
    out = []
    idx = 0
    bits = 0
    total = 0
    mask = (1 << b) - 1
    for _ in range(out_len):
        while bits < b:
            total = (total << 8) | x[idx]
            idx += 1
            bits += 8
        bits -= b
        out.append((total >> bits) & mask)
    return out


def _wots_msg_digits(msg: bytes) -> list[int]:
    digits = _base_2b(msg, LG_W, LEN1)
    csum = sum((W - 1) - d for d in digits)
    csum_shifted = csum << 4
    csum_bytes = bytes([(csum_shifted >> 8) & 0xFF, csum_shifted & 0xFF])
    digits.extend(_base_2b(csum_bytes, LG_W, LEN2))
    return digits


def _wots_chain(base, x: bytes, start: int, steps: int, adrs: AdrsC) -> bytes:
    cur = x
    for j in range(start, start + steps):
        adrs.set_hash_or_index(j)
        cur = _f(base, adrs, cur)
    return cur


def _wots_pk_gen(base, sk_seed: bytes, adrs: AdrsC) -> bytes:
    sk_adrs = adrs.copy()
    sk_adrs.set_type_and_clear(ADRS_WOTS_PRF)
    sk_adrs.set_key_pair(adrs.get_key_pair())
    parts = []
    for i in range(LEN):
        sk_adrs.set_chain_or_height(i)
        sk_adrs.set_hash_or_index(0)
        sk_i = _prf(base, sk_seed, sk_adrs)
        adrs.set_chain_or_height(i)
        parts.append(_wots_chain(base, sk_i, 0, W - 1, adrs))
    pk_adrs = adrs.copy()
    pk_adrs.set_type_and_clear(ADRS_WOTS_PK)
    pk_adrs.set_key_pair(adrs.get_key_pair())
    return _t_l(base, pk_adrs, parts)


def _wots_sign(base, msg: bytes, sk_seed: bytes, adrs: AdrsC) -> bytes:
    digits = _wots_msg_digits(msg)
    sk_adrs = adrs.copy()
    sk_adrs.set_type_and_clear(ADRS_WOTS_PRF)
    sk_adrs.set_key_pair(adrs.get_key_pair())
    out = bytearray()
    for i in range(LEN):
        sk_adrs.set_chain_or_height(i)
        sk_adrs.set_hash_or_index(0)
        sk_i = _prf(base, sk_seed, sk_adrs)
        adrs.set_chain_or_height(i)
        out.extend(_wots_chain(base, sk_i, 0, digits[i], adrs))
    return bytes(out)


def _xmss_sign_and_root(
    base, msg: bytes | None, sk_seed: bytes, idx: int, adrs: AdrsC
) -> tuple[bytes, list[bytes], bytes]:
    """Compute one XMSS tree root and (when `msg` is not None) signature + auth path in one pass."""
    leaves = [b""] * (1 << HP)
    wots_sig = b""
    layer_tree_adrs = adrs.copy()
    for leaf_i in range(1 << HP):
        wa = layer_tree_adrs.copy()
        wa.set_type_and_clear(ADRS_WOTS_HASH)
        wa.set_key_pair(leaf_i)
        if msg is not None and leaf_i == idx:
            wots_sig = _wots_sign(base, msg, sk_seed, wa.copy())
        leaves[leaf_i] = _wots_pk_gen(base, sk_seed, wa)

    level = leaves
    auth: list[bytes] = []
    tree_adrs = layer_tree_adrs.copy()
    tree_adrs.set_type_and_clear(ADRS_TREE)
    cur_idx = idx
    for height in range(1, HP + 1):
        if msg is not None:
            auth.append(level[cur_idx ^ 1])
        next_level = []
        tree_adrs.set_chain_or_height(height)
        for j in range(0, len(level), 2):
            tree_adrs.set_hash_or_index(j // 2)
            next_level.append(_h(base, tree_adrs, level[j], level[j + 1]))
        level = next_level
        cur_idx >>= 1
    return wots_sig, auth, level[0]


def _ht_sign(
    base, msg: bytes, sk_seed: bytes, idx_tree: int, idx_leaf: int
) -> bytes:
    sig_ht = bytearray()
    adrs = AdrsC()
    adrs.set_layer(0)
    adrs.set_tree(idx_tree)
    wots_sig, auth, root = _xmss_sign_and_root(base, msg, sk_seed, idx_leaf, adrs)
    sig_ht.extend(wots_sig)
    for a_node in auth:
        sig_ht.extend(a_node)
    for j in range(1, D):
        leaf = idx_tree & ((1 << HP) - 1)
        idx_tree >>= HP
        adrs.set_layer(j)
        adrs.set_tree(idx_tree)
        wots_sig, auth, root = _xmss_sign_and_root(base, root, sk_seed, leaf, adrs)
        sig_ht.extend(wots_sig)
        for a_node in auth:
            sig_ht.extend(a_node)
    return bytes(sig_ht)


def _fors_sign_and_pk(base, md: bytes, sk_seed: bytes, adrs: AdrsC) -> tuple[bytes, bytes]:
    indices = _base_2b(md, A, K)
    sig_fors = bytearray()
    roots: list[bytes] = []
    tree_size = 1 << A
    for i, idx_i in enumerate(indices):
        sk_adrs = adrs.copy()
        sk_adrs.set_type_and_clear(ADRS_FORS_PRF)
        sk_adrs.set_key_pair(adrs.get_key_pair())
        sk_adrs.set_chain_or_height(0)

        fa = adrs.copy()
        fa.set_type_and_clear(ADRS_FORS_TREE)
        fa.set_key_pair(adrs.get_key_pair())
        fa.set_chain_or_height(0)

        level = []
        sk_target = b""
        base_off = i * tree_size
        for leaf in range(tree_size):
            sk_adrs.set_hash_or_index(base_off + leaf)
            sk_val = _prf(base, sk_seed, sk_adrs)
            if leaf == idx_i:
                sk_target = sk_val
            fa.set_hash_or_index(base_off + leaf)
            level.append(_f(base, fa, sk_val))

        sig_fors.extend(sk_target)
        cur_idx = idx_i
        row_off = base_off
        for height in range(1, A + 1):
            sig_fors.extend(level[cur_idx ^ 1])
            row_off >>= 1
            fa.set_chain_or_height(height)
            next_level = []
            for j in range(0, len(level), 2):
                fa.set_hash_or_index(row_off + (j // 2))
                next_level.append(_h(base, fa, level[j], level[j + 1]))
            level = next_level
            cur_idx >>= 1
        roots.append(level[0])

    pk_adrs = adrs.copy()
    pk_adrs.set_type_and_clear(ADRS_FORS_ROOTS)
    pk_adrs.set_key_pair(adrs.get_key_pair())
    return bytes(sig_fors), _t_l(base, pk_adrs, roots)


def slh_keygen(sk_seed: bytes, sk_prf: bytes, pk_seed: bytes) -> tuple[bytes, bytes]:
    assert len(sk_seed) == N and len(sk_prf) == N and len(pk_seed) == N
    base = _seed_sha(pk_seed)
    adrs = AdrsC()
    adrs.set_layer(D - 1)
    adrs.set_tree(0)
    _, _, pk_root = _xmss_sign_and_root(base, None, sk_seed, 0, adrs)
    pk = pk_seed + pk_root
    sk = sk_seed + sk_prf + pk
    return sk, pk


def slh_sign_pure(
    sk: bytes, message: bytes, ctx: bytes = b"", add_rand: bytes | None = None
) -> bytes:
    if len(sk) != SK_BYTES:
        raise ValueError(f"invalid SLH-DSA-SHA2-128s secret key length ({len(sk)})")
    if len(ctx) > 255:
        raise ValueError("context must be <= 255 bytes")
    sk_seed = sk[0:N]
    sk_prf = sk[N : 2 * N]
    pk_seed = sk[2 * N : 3 * N]
    pk_root = sk[3 * N : 4 * N]

    m_prime = bytes([0x00, len(ctx)]) + ctx + message
    opt_rand = pk_seed if add_rand is None else add_rand
    if len(opt_rand) != N:
        raise ValueError("add_rand must be 16 bytes")
    r = _prf_msg(sk_prf, opt_rand, m_prime)
    digest = _h_msg(r, pk_seed, pk_root, m_prime)
    md = digest[:MD_LEN]
    idx_tree = int.from_bytes(digest[MD_LEN : MD_LEN + IDX_TREE_LEN], "big") & ((1 << (H - HP)) - 1)
    idx_leaf = int.from_bytes(
        digest[MD_LEN + IDX_TREE_LEN : MD_LEN + IDX_TREE_LEN + IDX_LEAF_LEN], "big"
    ) & ((1 << HP) - 1)

    base = _seed_sha(pk_seed)
    adrs = AdrsC()
    adrs.set_tree(idx_tree)
    adrs.set_type_and_clear(ADRS_FORS_TREE)
    adrs.set_key_pair(idx_leaf)

    sig_fors, pk_fors = _fors_sign_and_pk(base, md, sk_seed, adrs)
    sig_ht = _ht_sign(base, pk_fors, sk_seed, idx_tree, idx_leaf)
    sig = r + sig_fors + sig_ht
    assert len(sig) == SIG_BYTES
    return sig


def _is_link_or_junction(p: Path) -> bool:
    if p.is_symlink():
        return True
    is_junc = getattr(p, "is_junction", None)
    if is_junc is not None and is_junc():
        return True
    if os.name == "nt" and p.exists():
        import stat
        st = os.lstat(p)
        file_attrs = getattr(st, "st_file_attributes", 0)
        if file_attrs & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x0400):
            return True
    return False


def _assert_outside_repo(path: Path, repo_root: Path | None) -> Path:
    raw_str = str(path)
    if raw_str.startswith("\\\\"):
        raise SystemExit(f"REFUSED: key path must be a plain local drive path: {path}")
    # Check leaf and all existing ancestors for symlinks or Windows junctions/reparse points.
    cur = path
    while True:
        if cur.exists() or cur.is_symlink():
            if _is_link_or_junction(cur):
                raise SystemExit(f"REFUSED: key path must not traverse a symlink/junction: {cur}")
        parent = cur.parent
        if parent == cur:
            break
        cur = parent
    resolved = path.resolve(strict=False)
    effective_repo = repo_root if repo_root is not None else Path(__file__).resolve().parent.parent
    rr = effective_repo.resolve(strict=False)
    try:
        resolved.relative_to(rr)
    except ValueError:
        pass
    else:
        raise SystemExit(
            f"REFUSED: private key path must be OUTSIDE the repository ({resolved})"
        )
    return resolved


def _write_bytes_atomic(path: Path, data: bytes) -> None:
    tmp = path.with_name(path.name + ".tmp")
    if tmp.exists() and _is_link_or_junction(tmp):
        raise SystemExit(f"REFUSED: temp file path cannot be a symlink/junction: {tmp}")
    try:
        with open(tmp, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        if tmp.exists():
            try:
                tmp.unlink()
            except OSError:
                pass
        raise


def _derive_key(passphrase: str, salt: bytes) -> bytes:
    kdf = Scrypt(salt=salt, length=32, n=2**15, r=8, p=1)
    return kdf.derive(passphrase.encode("utf-8"))


def _save_slh_sk(path: Path, sk: bytes, passphrase: str | None) -> None:
    if passphrase:
        salt = secrets.token_bytes(16)
        nonce = secrets.token_bytes(12)
        aes = AESGCM(_derive_key(passphrase, salt))
        ct = aes.encrypt(nonce, sk, SLH_MAGIC)
        data = SLH_MAGIC + salt + nonce + ct
    else:
        data = SLH_RAW_MAGIC + sk
    _write_bytes_atomic(path, data)


def _load_slh_sk(path: Path, passphrase: str | None) -> bytes:
    raw = path.read_bytes()
    if raw.startswith(SLH_RAW_MAGIC):
        sk = raw[len(SLH_RAW_MAGIC) :]
        if len(sk) != SK_BYTES:
            raise SystemExit("corrupt SLH-DSA secret key file")
        return sk
    if raw.startswith(SLH_MAGIC):
        min_len = len(SLH_MAGIC) + 16 + 12 + SK_BYTES + 16
        if len(raw) < min_len:
            raise SystemExit("corrupt or truncated encrypted SLH-DSA key file")
        if passphrase is None:
            passphrase = getpass.getpass("Enter passphrase for SLH-DSA private key: ")
        off = len(SLH_MAGIC)
        salt = raw[off : off + 16]
        nonce = raw[off + 16 : off + 28]
        ct = raw[off + 28 :]
        aes = AESGCM(_derive_key(passphrase, salt))
        try:
            sk = aes.decrypt(nonce, ct, SLH_MAGIC)
        except InvalidTag:
            raise SystemExit("wrong passphrase or corrupted SLH-DSA private key file") from None
        if len(sk) != SK_BYTES:
            raise SystemExit("corrupt decrypted SLH-DSA secret key")
        return sk
    raise SystemExit("unrecognized SLH-DSA key file format")


def _format_rust_key_array(name: str, data: bytes) -> str:
    hex_bytes = [f"0x{b:02x}" for b in data]
    rows = [", ".join(hex_bytes[i : i + 8]) for i in range(0, len(hex_bytes), 8)]
    inner = ",\n    ".join(rows)
    return f"pub const {name}: Option<[u8; {len(data)}]> = Some([\n    {inner},\n]);"


def _cmd_keygen(args: argparse.Namespace) -> None:
    repo_root = Path(args.repo_root) if args.repo_root else None
    key_dir = _assert_outside_repo(Path(args.out_dir), repo_root)
    key_dir.mkdir(parents=True, exist_ok=True)
    ed_path = _assert_outside_repo(key_dir / "ed25519.key", repo_root)
    slh_path = _assert_outside_repo(key_dir / "slh-dsa-sha2-128s.key", repo_root)
    pub_out = _assert_outside_repo(key_dir / "public-keys.rs.txt", repo_root)

    if (ed_path.exists() or slh_path.exists()) and not args.force:
        raise SystemExit(
            f"Refusing to overwrite existing keys in {key_dir} (pass --force if intentional)."
        )

    passphrase: str | None = None
    if not args.no_passphrase:
        pw1 = getpass.getpass("Create passphrase to encrypt offline private keys: ")
        if len(pw1) < 12:
            raise SystemExit("Passphrase must be at least 12 characters.")
        pw2 = getpass.getpass("Confirm passphrase: ")
        if pw1 != pw2:
            raise SystemExit("Passphrases did not match.")
        passphrase = pw1

    # 1. Generate RFC 8032 Ed25519 keypair.
    ed_sk = Ed25519PrivateKey.generate()
    ed_enc = (
        serialization.BestAvailableEncryption(passphrase.encode("utf-8"))
        if passphrase
        else serialization.NoEncryption()
    )
    _write_bytes_atomic(
        ed_path,
        ed_sk.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.PKCS8,
            encryption_algorithm=ed_enc,
        ),
    )
    ed_pk = ed_sk.public_key().public_bytes(
        encoding=serialization.Encoding.Raw,
        format=serialization.PublicFormat.Raw,
    )

    # 2. Generate FIPS 205 SLH-DSA-SHA2-128s keypair (takes ~1s in pure Python).
    print("Generating FIPS 205 SLH-DSA-SHA2-128s keypair (offline)...")
    slh_sk, slh_pk = slh_keygen(
        secrets.token_bytes(N), secrets.token_bytes(N), secrets.token_bytes(N)
    )
    _save_slh_sk(slh_path, slh_sk, passphrase)

    # Write ONLY public keys to public-keys.rs.txt (zero private key material).
    snippet = "\n\n".join(
        [
            "// Paste these PUBLIC keys ONLY into src/updater.rs (never commit private .key files).",
            _format_rust_key_array("PINNED_ED25519_PUBKEY", ed_pk),
            _format_rust_key_array("PINNED_SLH_DSA_PUBKEY", slh_pk),
            f"// Ed25519 pubkey hex: {ed_pk.hex()}",
            f"// SLH-DSA pubkey hex: {slh_pk.hex()}",
            "",
        ]
    )
    _write_bytes_atomic(pub_out, snippet.encode("utf-8"))

    print(f"Created encrypted private keys in {key_dir} (NEVER printed here).")
    print(f"Public key constants written to: {pub_out}")


def _cmd_sign_ed25519(args: argparse.Namespace) -> None:
    repo_root = Path(args.repo_root) if args.repo_root else None
    key_path = _assert_outside_repo(Path(args.key), repo_root)
    raw = key_path.read_bytes()
    try:
        sk = serialization.load_pem_private_key(raw, password=None)
    except TypeError:
        pw = getpass.getpass("Enter passphrase for Ed25519 private key: ")
        sk = serialization.load_pem_private_key(raw, password=pw.encode("utf-8"))
    if not isinstance(sk, Ed25519PrivateKey):
        raise SystemExit("key is not an Ed25519 private key")
    data = Path(args.infile).read_bytes()
    sig = sk.sign(data)
    assert len(sig) == 64
    Path(args.outfile).write_bytes(sig)


def _cmd_sign_slhdsa(args: argparse.Namespace) -> None:
    repo_root = Path(args.repo_root) if args.repo_root else None
    key_path = _assert_outside_repo(Path(args.key), repo_root)
    sk = _load_slh_sk(key_path, None)
    data = Path(args.infile).read_bytes()
    print("Signing SHA256SUMS.txt with SLH-DSA-SHA2-128s (pure mode, ~5-15s)...")
    sig = slh_sign_pure(sk, data, ctx=b"", add_rand=secrets.token_bytes(N))
    Path(args.outfile).write_bytes(sig)


def main() -> None:
    parser = argparse.ArgumentParser(description="Notipop-VR offline hybrid signer")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_kg = sub.add_parser("keygen", help="Generate offline Ed25519 + SLH-DSA-SHA2-128s keys")
    p_kg.add_argument("--out-dir", required=True)
    p_kg.add_argument("--repo-root", default=None)
    p_kg.add_argument("--no-passphrase", action="store_true")
    p_kg.add_argument("--force", action="store_true")
    p_kg.set_defaults(func=_cmd_keygen)

    p_ed = sub.add_parser("sign-ed25519", help="Sign file with Ed25519 (raw 64 B output)")
    p_ed.add_argument("--key", required=True)
    p_ed.add_argument("--in", dest="infile", required=True)
    p_ed.add_argument("--out", dest="outfile", required=True)
    p_ed.add_argument("--repo-root", default=None)
    p_ed.set_defaults(func=_cmd_sign_ed25519)

    p_pq = sub.add_parser("sign-slhdsa", help="Sign file with SLH-DSA-SHA2-128s (raw 7856 B output)")
    p_pq.add_argument("--key", required=True)
    p_pq.add_argument("--in", dest="infile", required=True)
    p_pq.add_argument("--out", dest="outfile", required=True)
    p_pq.add_argument("--repo-root", default=None)
    p_pq.set_defaults(func=_cmd_sign_slhdsa)

    args = parser.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
