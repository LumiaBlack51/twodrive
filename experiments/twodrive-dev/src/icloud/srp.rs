//! Apple web sign-in uses SRP-6a with the RFC 5054 2048-bit group,
//! SHA-256 and a protocol-dependent password prehash.
use super::*;
use base64::engine::general_purpose::STANDARD;
use crypto_bigint::{
    Encoding, U256, U512, U2048, impl_modulus,
    modular::constant_mod::{Residue, ResidueParams},
};
use ring::pbkdf2;
use zeroize::Zeroizing;

impl_modulus!(
    Group,
    U2048,
    "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC3192943DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310DCD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FBD5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF747359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E7303CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB694B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F9E4AFF73"
);
type Element = Residue<Group, { U2048::LIMBS }>;

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in parts {
        h.update(part);
    }
    h.finalize().into()
}

pub(super) struct Exchange {
    secret: U256,
    public: [u8; 256],
}
impl Exchange {
    pub(super) fn new() -> Self {
        use rand::RngCore;
        let mut secret = Zeroizing::new([0; 32]);
        rand::rngs::OsRng.fill_bytes(secret.as_mut());
        Self::from_secret(U256::from_be_bytes(*secret))
    }
    fn from_secret(secret: U256) -> Self {
        let public = Element::new(&U2048::from(2u64))
            .pow(&secret)
            .retrieve()
            .to_be_bytes();
        Self { secret, public }
    }
    pub(super) fn public(&self) -> String {
        STANDARD.encode(self.public)
    }
    pub(super) fn proofs(
        &self,
        account: &str,
        password: &str,
        challenge: &Value,
    ) -> anyhow::Result<(String, String)> {
        let decode = |key: &str| {
            STANDARD
                .decode(field(challenge, key)?)
                .context("无效的 Apple 认证参数")
        };
        let salt = decode("salt")?;
        let server = decode("b")?;
        ensure!(
            (1..=256).contains(&server.len()) && (8..=128).contains(&salt.len()),
            "无效的 Apple 认证长度"
        );
        let mut b = [0u8; 256];
        b[256 - server.len()..].copy_from_slice(&server);
        let number = U2048::from_be_bytes(b);
        ensure!(
            number > U2048::ZERO && number < Group::MODULUS,
            "无效的 Apple 认证公钥"
        );
        let rounds = challenge["iteration"]
            .as_u64()
            .filter(|n| (1..=1_000_000).contains(n))
            .context("无效的 Apple 认证迭代参数")?;
        let digest = Zeroizing::new(Sha256::digest(password.as_bytes()).to_vec());
        let input = match field(challenge, "protocol")? {
            "s2k" => digest,
            "s2k_fo" => {
                Zeroizing::new(format!("{:x}", Sha256::digest(password.as_bytes())).into_bytes())
            }
            _ => bail!("不支持的 Apple 认证协议"),
        };
        let mut derived = Zeroizing::new([0u8; 32]);
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            std::num::NonZeroU32::new(rounds as u32).unwrap(),
            &salt,
            &input,
            derived.as_mut(),
        );
        let g = U2048::from(2u64);
        let modulus = Group::MODULUS.to_be_bytes();
        let k = U256::from_be_bytes(hash(&[&modulus, &g.to_be_bytes()]));
        let x = U256::from_be_bytes(hash(&[&salt, &hash(&[b":", derived.as_ref()])]));
        let u = U256::from_be_bytes(hash(&[&self.public, &b]));
        ensure!(u != U256::ZERO, "Apple 认证挑战无效");
        let exp: U512 = u.mul(&x).wrapping_add(&self.secret.resize());
        let base = Element::new(&number) - Element::new(&k.resize()) * Element::new(&g).pow(&x);
        ensure!(base != Element::ZERO, "Apple 认证挑战无效");
        let key = hash(&[&base.pow(&exp).retrieve().to_be_bytes()]);
        let mut prefix = hash(&[&modulus]);
        for (byte, g) in prefix.iter_mut().zip(hash(&[&g.to_be_bytes()])) {
            *byte ^= g
        }
        let m1 = hash(&[
            &prefix,
            &hash(&[account.as_bytes()]),
            &salt,
            &self.public,
            &b,
            &key,
        ]);
        Ok((
            STANDARD.encode(m1),
            STANDARD.encode(hash(&[&self.public, &m1, &key])),
        ))
    }
}

#[test]
fn both_password_derivations_match_independent_python_vectors() {
    let exchange = Exchange::from_secret(U256::from(19u64));
    for (protocol, m1, m2) in [
        (
            "s2k",
            "1VM66RDj8/FCzRn1YzyGY9toteTGq+kZ2mBPpYOYF3U=",
            "CocVDzDpSoGj4xCa0GGscQ521+ztJFeX9GG5MNkexD4=",
        ),
        (
            "s2k_fo",
            "z4ZoJtIsby2bk05VQlNz4AOk/7qI75YqAQ2QmUwE8BI=",
            "VC+B7deLtr19RcXKglcJcWOTJXaWDAIJtHrH7yPPcKM=",
        ),
    ] {
        let mut challenge = json!({"salt":"MDEyMzQ1Njc4OWFiY2RlZg==","b":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAphhzs9usD+DyxS0wL5K18+bOFOxN0oLI4VbOUlH1M6I9F0daqxN9d7we4tGezAbldwLh2ipW+Tj4P/moujndmJLDqjzb87FivSIEhKkVjGRMydqZvv5VXtQQK74fOfzl49kfMhVFMUb8EiGKz1GU7/GtOAuZwD7eVoBz+0V5XInfJXVz7eo3Dxd0QA5M7eaZBJsIthC31kQuUt8gIm2PkQ==","protocol":protocol,"iteration":77});
        let proof = |v: &Value| exchange.proofs("user@example.invalid", "fictional password", v);
        assert_eq!(proof(&challenge).unwrap(), (m1.into(), m2.into()));
        challenge["iteration"] = json!(1000001);
        assert!(proof(&challenge).is_err());
        challenge["iteration"] = json!(77);
        challenge["b"] = json!("AA==");
        assert!(proof(&challenge).is_err());
    }
}
