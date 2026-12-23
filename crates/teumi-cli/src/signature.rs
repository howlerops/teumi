//! Signatures of releases. The release workflow signs `SHA256SUMS` with
//! `ssh-keygen -Y sign`; this checks that signature (the SSHSIG format,
//! PROTOCOL.sshsig in OpenSSH) against the public keys compiled in, so that
//! whoever can change a release's files still cannot make Teumi install them.
//!
//! `install.sh` checks the same signature with `ssh-keygen -Y verify`.

use anyhow::{anyhow, bail, ensure};
use base64::Engine as _;
use ring::signature::{UnparsedPublicKey, ED25519};

/// `packaging/release-key.pub`: the keys a release may be signed with.
const KEYS: &str = include_str!("../../../packaging/release-key.pub");
/// What the key signs, so that no other signature of it passes for one.
const NAMESPACE: &str = "teumi-release";
const KEY_TYPE: &[u8] = b"ssh-ed25519";

/// Whether this build knows a key. Without one there is nothing to check.
pub fn wanted() -> bool {
    !keys(KEYS).is_empty()
}

/// Check that `signature` is one over `sums` by a key of this build.
pub fn verify(sums: &str, signature: &str) -> anyhow::Result<()> {
    verify_with(&keys(KEYS), sums, signature)
}

/// The raw keys of `ssh-ed25519 <base64> <comment>` lines.
fn keys(text: &str) -> Vec<[u8; 32]> {
    let key = |line: &str| {
        let data = line.strip_prefix("ssh-ed25519 ")?.split_whitespace().next();
        let blob = base64::engine::general_purpose::STANDARD.decode(data?);
        let blob = blob.ok()?;
        let mut rest = blob.as_slice();
        (string(&mut rest)? == KEY_TYPE).then_some(())?;
        string(&mut rest)?.try_into().ok()
    };
    text.lines().filter_map(key).collect()
}

/// The next length-prefixed string of an SSH blob.
fn string<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, tail) = rest.split_first_chunk::<4>()?;
    let (value, tail) = tail.split_at_checked(u32::from_be_bytes(*len) as usize)?;
    *rest = tail;
    Some(value)
}

fn verify_with(keys: &[[u8; 32]], sums: &str, signature: &str) -> anyhow::Result<()> {
    let malformed = || anyhow!("the release's signature is malformed");
    let armored: String = signature
        .trim()
        .strip_prefix("-----BEGIN SSH SIGNATURE-----")
        .and_then(|rest| rest.strip_suffix("-----END SSH SIGNATURE-----"))
        .ok_or_else(malformed)?
        .split_whitespace()
        .collect();
    let blob = base64::engine::general_purpose::STANDARD
        .decode(armored)
        .map_err(|_| malformed())?;
    // Magic and version, the key that signed, what for, a reserved field, the
    // hash, and the signature proper.
    let mut rest = blob
        .strip_prefix(b"SSHSIG\0\0\0\x01")
        .ok_or_else(malformed)?;
    let mut next = || string(&mut rest).ok_or_else(malformed);
    let (_key, namespace, reserved, hash) = (next()?, next()?, next()?, next()?);
    let mut signature = next()?;
    ensure!(
        namespace == NAMESPACE.as_bytes() && hash == b"sha512",
        "the release's signature is for something else"
    );
    let kind = string(&mut signature).ok_or_else(malformed)?;
    let raw = string(&mut signature).ok_or_else(malformed)?;
    ensure!(
        kind == KEY_TYPE,
        "the release is signed with another kind of key"
    );

    let digest = ring::digest::digest(&ring::digest::SHA512, sums.as_bytes());
    let mut signed = b"SSHSIG".to_vec();
    for part in [namespace, reserved, hash, digest.as_ref()] {
        signed.extend((part.len() as u32).to_be_bytes());
        signed.extend(part);
    }
    // Which key the blob names proves nothing; ours have to fit.
    if !keys.iter().any(|key| {
        UnparsedPublicKey::new(&ED25519, key)
            .verify(&signed, raw)
            .is_ok()
    }) {
        bail!("the release is not signed with Teumi's key - nothing was changed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made with ssh-keygen; the private half was thrown away.
    const PUBLIC: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIODg1arPNtqFxb8onN0813imEvHXLMYwRpigpTNsg7ek teumi-test";
    const SUMS: &str =
        "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881  teumi-test.tar.gz\n";
    const SIGNATURE: &str = "-----BEGIN SSH SIGNATURE-----\nU1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg4ODVqs822oXFvyic3TzXeKYS8d\ncsxjBGmKClM2yDt6QAAAANdGV1bWktcmVsZWFzZQAAAAAAAAAGc2hhNTEyAAAAUwAAAAtz\nc2gtZWQyNTUxOQAAAECTHuLWM2bmc28j0r5/2gPPP08XrsN0CrTqLOjbKwgoRzRiFY9jZk\nfvevIME2qnbrM/doLi/Uw7+gTUxmDEn/sN\n-----END SSH SIGNATURE-----";
    const OTHER_USE: &str = "-----BEGIN SSH SIGNATURE-----\nU1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg4ODVqs822oXFvyic3TzXeKYS8d\ncsxjBGmKClM2yDt6QAAAADZ2l0AAAAAAAAAAZzaGE1MTIAAABTAAAAC3NzaC1lZDI1NTE5\nAAAAQIxoZ04TeehhmJZACimHUlkaEhxSpnHDyJN4zq8Su27btcU0bhmoqkmSseldRkF3yM\nJw/v8f+DUdZPRdG5qrgAI=\n-----END SSH SIGNATURE-----";

    /// `SHA256SUMS` of v0.1.9 and its signature, as published.
    const V0_1_9_SUMS: &str = "\
253457109ca7d9e25cb0abd951f2079af9b3e86cedcbbfd0acc46dd72b6f5fb3  teumi-aarch64-apple-darwin.tar.gz\n\
2d18003e797363cc27f6167195598282939605b6675bfc66de61b5eba39ac6a7  teumi-x86_64-unknown-linux-gnu.tar.gz\n\
547ebdd6449bb9615c20b792612337e467c7d74f231d9198f22c3c17ac397245  modron-aarch64-apple-darwin.tar.gz\n\
6567518113503a45a03293367bc5ad0d2d163119f52bf3b66f4be2b6c73d5807  modron-x86_64-unknown-linux-gnu.tar.gz\n\
";
    const V0_1_9_SIGNATURE: &str = "-----BEGIN SSH SIGNATURE-----\nU1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAg+6+LITJU0JNagebmGgIj5xuZxM\nTRigQPgPxYRAnGLQEAAAANdGV1bWktcmVsZWFzZQAAAAAAAAAGc2hhNTEyAAAAUwAAAAtz\nc2gtZWQyNTUxOQAAAEBkvZAj5IzQ9UBdS14YkbaxCgABBpZMskFeUrNpqTxMRVVoQIDvna\n6Pq8F1BVsQtLFe8uBhyvK0lj9oE47iLHAC\n-----END SSH SIGNATURE-----";

    #[test]
    fn what_ssh_keygen_signs_is_accepted_and_nothing_else() {
        let ours = keys(&format!("# a comment\n{PUBLIC}\n"));
        assert_eq!(ours.len(), 1);
        verify_with(&ours, SUMS, SIGNATURE).unwrap();
        verify_with(&[[7; 32], ours[0]], SUMS, SIGNATURE).unwrap();
        let refused = |keys: &[[u8; 32]], sums: &str, signature: &str| {
            let said = verify_with(keys, sums, signature).unwrap_err();
            said.to_string()
        };
        assert!(refused(&ours, &SUMS.replace("teumi", "other"), SIGNATURE).contains("not signed"));
        assert!(refused(&[[7; 32]], SUMS, SIGNATURE).contains("not signed"));
        assert!(refused(&[], SUMS, SIGNATURE).contains("not signed"));
        assert!(refused(&ours, SUMS, OTHER_USE).contains("something else"));
        for broken in ["", "x", &SIGNATURE[..80], &SIGNATURE.replacen('U', "V", 1)] {
            assert!(
                refused(&ours, SUMS, broken).contains("malformed"),
                "{broken}"
            );
        }
    }

    /// The first signed release, against the key in the repository.
    #[test]
    fn a_published_release_is_accepted() {
        verify(V0_1_9_SUMS, V0_1_9_SIGNATURE).unwrap();
        assert!(verify(&V0_1_9_SUMS.replace("teumi", "other"), V0_1_9_SIGNATURE).is_err());
    }

    #[test]
    fn install_sh_knows_the_same_keys() {
        let script = include_str!("../../../install.sh");
        let line = script
            .lines()
            .find_map(|l| l.strip_prefix("RELEASE_KEY=\""));
        let there = keys(line.unwrap().trim_end_matches('"'));
        assert_eq!(
            there,
            keys(KEYS),
            "copy packaging/release-key.pub to install.sh"
        );
    }
}
