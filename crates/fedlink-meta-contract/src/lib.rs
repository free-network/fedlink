//! A fedlink bridge's meta contract (see `fedlink_core::portal`).
//!
//! Parameters: bridge key ‖ portal app path. State: [`MetaState`] as JSON,
//! the bridge's signed config plus every registration. Updates are a full
//! state or a [`MetaDelta`]: the higher config version wins, registrations
//! are added (one per persona and app key) and never removed.
//!
//! A registration is admitted by its Viso sign-in certificate for the
//! portal's app path naming the app key, and the app key's signature. A PoH
//! or ghostkey badge (`viso_auth::Credential::check`) is optional: the bridge
//! asks for one before giving out a subdomain. A badged registration replaces
//! a bare one of the same persona and app key; among alike ones, the higher
//! counter wins (a device raises it to send its registration again).
//!
//! ponytail: registrations only grow, capped at [`MAX_REGISTRATIONS`]; a new
//! code version (the pointer) starts a fresh list the bridge carries over.

use ed25519_dalek::VerifyingKey;
use fedlink_core::portal::{MetaState, Registration, SignedConfig, parse_meta_params};
use serde::{Deserialize, Serialize};
use viso_auth::{Cert, Credential, PohIssuer, Proof};

pub const MAX_REGISTRATIONS: usize = 10_000;

/// An update that adds registrations and/or a newer config.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct MetaDelta {
    pub config: Option<SignedConfig>,
    pub registrations: Vec<Registration>,
}

/// A registration's credential: Viso's, with a badge, or the sign-in
/// certificate alone.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(untagged)]
pub enum AnyCredential {
    Badged(Credential),
    Bare { persona: [u8; 32], cert: Cert },
}

/// Who a registration admits.
#[derive(Clone, Debug, PartialEq)]
pub struct Registrant {
    pub persona: VerifyingKey,
    pub app_key: VerifyingKey,
    /// The badge, if the credential has one.
    pub proof: Option<Proof>,
}

impl Registrant {
    fn id(&self) -> ([u8; 32], [u8; 32]) {
        (self.persona.to_bytes(), self.app_key.to_bytes())
    }
}

/// Checks one registration for the meta contract of `params`.
pub fn check_registration(
    r: &Registration,
    params: &[u8],
    issuers: &[PohIssuer<'_>],
) -> Result<Registrant, String> {
    let (_, app_path) = parse_meta_params(params)?;
    let credential: AnyCredential =
        serde_json::from_slice(&r.credential).map_err(|e| e.to_string())?;
    let who = match credential {
        AnyCredential::Badged(c) => {
            let e = c.check_with(app_path, issuers)?;
            Registrant {
                persona: e.persona,
                app_key: e.app_key,
                proof: Some(e.proof),
            }
        }
        AnyCredential::Bare { persona, cert } => Registrant {
            persona: VerifyingKey::from_bytes(&persona).map_err(|e| e.to_string())?,
            app_key: viso_auth::owner_app_key(&persona, app_path, &cert)?,
            proof: None,
        },
    };
    r.verify(&who.app_key, params)?;
    Ok(who)
}

/// Parses and checks a whole state.
pub fn check_state(
    state: &[u8],
    params: &[u8],
    issuers: &[PohIssuer<'_>],
) -> Result<MetaState, String> {
    let (bridge, _) = parse_meta_params(params)?;
    let s: MetaState = serde_json::from_slice(state).map_err(|e| e.to_string())?;
    s.config.verify(&bridge, params)?;
    if s.registrations.len() > MAX_REGISTRATIONS {
        return Err("too many registrations".into());
    }
    let mut seen = Vec::with_capacity(s.registrations.len());
    for r in &s.registrations {
        let id = check_registration(r, params, issuers)?.id();
        if seen.contains(&id) {
            return Err("duplicate registration".into());
        }
        seen.push(id);
    }
    Ok(s)
}

/// Applies `delta` to `state` (`None`: nothing stored yet, then the delta
/// must bring a config).
pub fn merge(
    state: Option<MetaState>,
    delta: MetaDelta,
    params: &[u8],
    issuers: &[PohIssuer<'_>],
) -> Result<MetaState, String> {
    let (bridge, _) = parse_meta_params(params)?;
    if let Some(c) = &delta.config {
        c.verify(&bridge, params)?;
    }
    let mut s = match (state, delta.config) {
        (Some(mut s), Some(c)) => {
            if c.config.version > s.config.config.version {
                s.config = c;
            }
            s
        }
        (Some(s), None) => s,
        (None, Some(config)) => MetaState {
            config,
            registrations: Vec::new(),
        },
        (None, None) => return Err("the first update needs the bridge's config".into()),
    };
    // Per registration: its id, whether it has a badge, and its counter
    // (stored ones were checked when added).
    let mut seen: Vec<_> = s
        .registrations
        .iter()
        .map(|r| {
            check_registration(r, params, issuers)
                .map(|e| (e.id(), e.proof.is_some(), r.counter))
                .ok()
        })
        .collect();
    for r in delta.registrations {
        let e = check_registration(&r, params, issuers)?;
        let entry = Some((e.id(), e.proof.is_some(), r.counter));
        match seen
            .iter()
            .position(|x| x.is_some_and(|(id, ..)| id == e.id()))
        {
            None => {
                seen.push(entry);
                s.registrations.push(r);
            }
            // A badge came later: it replaces the bare registration. Among
            // alike ones, the higher counter wins.
            Some(i)
                if seen[i].is_some_and(|(_, badged, counter)| {
                    let has = e.proof.is_some();
                    (has && !badged) || (has == badged && r.counter > counter)
                }) =>
            {
                seen[i] = entry;
                s.registrations[i] = r;
            }
            Some(_) => {}
        }
    }
    if s.registrations.len() > MAX_REGISTRATIONS {
        return Err("too many registrations".into());
    }
    Ok(s)
}

/// What a node compares to decide whether a peer needs an update: the
/// config version and every registration's signature (which covers its
/// counter), sorted, so equal states summarize alike however they were
/// merged. A constant summary made nodes take every peer as up to date and
/// keep new registrations to themselves.
pub fn summary(s: &MetaState) -> Vec<u8> {
    let mut sigs: Vec<[u8; 64]> = s
        .registrations
        .iter()
        .map(|r| r.signature.to_bytes())
        .collect();
    sigs.sort_unstable();
    let mut out = s.config.config.version.to_be_bytes().to_vec();
    out.extend(sigs.iter().flatten());
    out
}

#[cfg(feature = "freenet-main-contract")]
mod entry {
    use freenet_stdlib::prelude::*;
    use viso_auth::POH_ISSUERS;

    use super::*;

    pub struct Contract;

    fn err(e: String) -> ContractError {
        ContractError::Other(e)
    }

    #[contract]
    impl ContractInterface for Contract {
        fn validate_state(
            parameters: Parameters<'static>,
            state: State<'static>,
            _related: RelatedContracts<'static>,
        ) -> Result<ValidateResult, ContractError> {
            check_state(state.as_ref(), parameters.as_ref(), POH_ISSUERS).map_err(err)?;
            Ok(ValidateResult::Valid)
        }

        fn update_state(
            parameters: Parameters<'static>,
            state: State<'static>,
            data: Vec<UpdateData<'static>>,
        ) -> Result<UpdateModification<'static>, ContractError> {
            let params = parameters.as_ref();
            let mut current = if state.as_ref().is_empty() {
                None
            } else {
                Some(
                    serde_json::from_slice::<MetaState>(state.as_ref())
                        .map_err(|e| err(e.to_string()))?,
                )
            };
            for d in data {
                let delta = match d {
                    UpdateData::State(s) => {
                        let s: MetaState =
                            serde_json::from_slice(s.as_ref()).map_err(|e| err(e.to_string()))?;
                        MetaDelta {
                            config: Some(s.config),
                            registrations: s.registrations,
                        }
                    }
                    UpdateData::Delta(d) => {
                        serde_json::from_slice(d.as_ref()).map_err(|e| err(e.to_string()))?
                    }
                    _ => return Err(ContractError::InvalidUpdate),
                };
                current = Some(merge(current, delta, params, POH_ISSUERS).map_err(err)?);
            }
            let s = current.ok_or(ContractError::InvalidUpdate)?;
            let bytes = serde_json::to_vec(&s).map_err(|e| err(e.to_string()))?;
            Ok(UpdateModification::valid(State::from(bytes)))
        }

        // ponytail: the whole state is the delta; registrations are small.
        fn summarize_state(
            _parameters: Parameters<'static>,
            state: State<'static>,
        ) -> Result<StateSummary<'static>, ContractError> {
            if state.as_ref().is_empty() {
                return Ok(StateSummary::from(Vec::new()));
            }
            let s: MetaState =
                serde_json::from_slice(state.as_ref()).map_err(|e| err(e.to_string()))?;
            Ok(StateSummary::from(summary(&s)))
        }

        fn get_state_delta(
            _parameters: Parameters<'static>,
            state: State<'static>,
            _summary: StateSummary<'static>,
        ) -> Result<StateDelta<'static>, ContractError> {
            let s: MetaState =
                serde_json::from_slice(state.as_ref()).map_err(|e| err(e.to_string()))?;
            let d = MetaDelta {
                config: Some(s.config),
                registrations: s.registrations,
            };
            Ok(StateDelta::from(
                serde_json::to_vec(&d).map_err(|e| err(e.to_string()))?,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use fedlink_core::portal::{Config, meta_params};
    use rand::rngs::OsRng;
    use viso_auth::Badge;
    use viso_auth::fixtures::{cert, issuer, slot};

    const APP: &str = "/v1/contract/web/Portal/";

    #[test]
    fn registrations_need_the_app_key_and_a_badge_may_come_later() {
        let bridge = SigningKey::generate(&mut OsRng);
        let params = meta_params(&bridge.verifying_key(), APP);
        let config = |version| {
            SignedConfig::sign(
                Config {
                    version,
                    domain: "b.example".into(),
                    approvals: true,
                },
                &bridge,
                &params,
            )
        };
        let (iss, kp) = issuer("github:age1y:2026", "github");
        let issuers = [iss];
        let person = |badge: bool| {
            let persona = SigningKey::generate(&mut OsRng);
            let app = SigningKey::generate(&mut OsRng);
            let pk = persona.verifying_key().to_bytes();
            let other = SigningKey::generate(&mut OsRng).verifying_key().to_bytes();
            let credential = Credential {
                persona: pk,
                cert: cert(&persona, &app, APP),
                // Someone else's badge does not count.
                badge: Badge::Poh(slot(&iss, &kp, if badge { &pk } else { &other })),
            };
            Registration::new(serde_json::to_vec(&credential).unwrap(), &app, &params)
        };

        assert!(merge(None, MetaDelta::default(), &params, &issuers).is_err());
        let s = merge(
            None,
            MetaDelta {
                config: Some(config(1)),
                registrations: vec![person(true)],
            },
            &params,
            &issuers,
        )
        .unwrap();
        assert_eq!(s.registrations.len(), 1);
        let bytes = serde_json::to_vec(&s).unwrap();
        check_state(&bytes, &params, &issuers).unwrap();
        assert!(check_state(&bytes, &params, &[]).is_err(), "unknown issuer");

        // Repeats are dropped, an older config is ignored, a forged one refused.
        let again = MetaDelta {
            config: Some(config(0)),
            registrations: s.registrations.clone(),
        };
        let s2 = merge(Some(s.clone()), again, &params, &issuers).unwrap();
        assert_eq!(s2, s);
        let forged = SignedConfig::sign(
            Config {
                version: 9,
                domain: "evil".into(),
                approvals: false,
            },
            &SigningKey::generate(&mut OsRng),
            &params,
        );
        let delta = MetaDelta {
            config: Some(forged),
            registrations: vec![],
        };
        assert!(merge(Some(s.clone()), delta, &params, &issuers).is_err());
        // A new registration changes the summary (else nodes would not pass it on);
        // the order registrations were merged in does not.
        let one = merge(
            Some(s.clone()),
            MetaDelta {
                config: None,
                registrations: vec![person(true)],
            },
            &params,
            &issuers,
        )
        .unwrap();
        assert_ne!(summary(&one), summary(&s));
        let mut swapped = one.clone();
        swapped.registrations.reverse();
        assert_eq!(summary(&swapped), summary(&one));
        // Someone else's badge is refused.
        let delta = MetaDelta {
            config: None,
            registrations: vec![person(false)],
        };
        assert!(merge(Some(s.clone()), delta, &params, &issuers).is_err());

        // No badge: admitted on the certificate alone; a badge later replaces it.
        let persona = SigningKey::generate(&mut OsRng);
        let app = SigningKey::generate(&mut OsRng);
        let pk = persona.verifying_key().to_bytes();
        let bare = AnyCredential::Bare {
            persona: pk,
            cert: cert(&persona, &app, APP),
        };
        let bare = Registration::new(serde_json::to_vec(&bare).unwrap(), &app, &params);
        assert_eq!(
            check_registration(&bare, &params, &issuers).unwrap().proof,
            None
        );
        let add = |s: &MetaState, r: &Registration| {
            merge(
                Some(s.clone()),
                MetaDelta {
                    config: None,
                    registrations: vec![r.clone()],
                },
                &params,
                &issuers,
            )
            .unwrap()
        };
        let s3 = add(&s, &bare);
        assert_eq!(s3.registrations.len(), 2);
        let badged = Credential {
            persona: pk,
            cert: cert(&persona, &app, APP),
            badge: Badge::Poh(slot(&iss, &kp, &pk)),
        };
        let badged = Registration::new(serde_json::to_vec(&badged).unwrap(), &app, &params);
        let s4 = add(&s3, &badged);
        assert_eq!(
            s4.registrations,
            [s.registrations[0].clone(), badged.clone()]
        );
        // ...and a bare one does not replace a badged one, even raised.
        assert_eq!(add(&s4, &bare), s4);
        let raised_bare = Registration::with_counter(bare.credential.clone(), &app, &params, 5);
        assert_eq!(add(&s4, &raised_bare), s4);
        // A raised badged one replaces it; a lower counter does not.
        let raised = Registration::with_counter(badged.credential.clone(), &app, &params, 2);
        let s5 = add(&s4, &raised);
        assert_eq!(s5.registrations[1], raised);
        let lower = Registration::with_counter(badged.credential.clone(), &app, &params, 1);
        assert_eq!(add(&s5, &lower), s5);
        check_state(&serde_json::to_vec(&s5).unwrap(), &params, &issuers).unwrap();
        // The counter is signed.
        let mut forged = raised.clone();
        forged.counter = 9;
        assert!(check_registration(&forged, &params, &issuers).is_err());
        // Counter 0 serializes as registrations did before it.
        assert!(!serde_json::to_string(&badged).unwrap().contains("counter"));
        check_state(&serde_json::to_vec(&s4).unwrap(), &params, &issuers).unwrap();
        // A certificate for another app key is refused.
        let wrong = AnyCredential::Bare {
            persona: pk,
            cert: cert(&persona, &SigningKey::generate(&mut OsRng), APP),
        };
        let wrong = Registration::new(serde_json::to_vec(&wrong).unwrap(), &app, &params);
        assert!(check_registration(&wrong, &params, &issuers).is_err());

        // Another portal's meta contract does not accept it.
        let elsewhere = meta_params(&bridge.verifying_key(), "/v1/contract/web/Other/");
        assert!(check_registration(&person(true), &elsewhere, &issuers).is_err());
    }
}
