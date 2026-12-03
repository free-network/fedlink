//! A fedlink bridge's meta contract (see `fedlink_core::portal`).
//!
//! Parameters: bridge key ‖ portal app path. State: [`MetaState`] as JSON,
//! the bridge's signed config plus every registration. Updates are a full
//! state or a [`MetaDelta`]: the higher config version wins, registrations
//! are added (one per persona and app key) and never removed.
//!
//! A registration is admitted by its Viso credential: a sign-in certificate
//! for the portal's app path naming the app key, plus a PoH or ghostkey badge
//! (`viso_auth::Credential::check`), and the app key's signature.
//!
//! ponytail: registrations only grow, capped at [`MAX_REGISTRATIONS`]; a new
//! code version (the pointer) starts a fresh list the bridge carries over.

use fedlink_core::portal::{MetaState, Registration, SignedConfig, parse_meta_params};
use serde::{Deserialize, Serialize};
use viso_auth::{Credential, Editor, PohIssuer};

pub const MAX_REGISTRATIONS: usize = 10_000;

/// An update that adds registrations and/or a newer config.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct MetaDelta {
    pub config: Option<SignedConfig>,
    pub registrations: Vec<Registration>,
}

/// Checks one registration for the meta contract of `params`.
pub fn check_registration(
    r: &Registration,
    params: &[u8],
    issuers: &[PohIssuer<'_>],
) -> Result<Editor, String> {
    let (_, app_path) = parse_meta_params(params)?;
    let credential: Credential =
        serde_json::from_slice(&r.credential).map_err(|e| e.to_string())?;
    let editor = credential.check_with(app_path, issuers)?;
    r.verify(&editor.app_key, params)?;
    Ok(editor)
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
        let e = check_registration(r, params, issuers)?;
        let id = (e.persona.to_bytes(), e.app_key.to_bytes());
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
    let mut seen: Vec<_> = s
        .registrations
        .iter()
        .filter_map(|r| check_registration(r, params, issuers).ok())
        .map(|e| (e.persona.to_bytes(), e.app_key.to_bytes()))
        .collect();
    for r in delta.registrations {
        let e = check_registration(&r, params, issuers)?;
        let id = (e.persona.to_bytes(), e.app_key.to_bytes());
        if !seen.contains(&id) {
            seen.push(id);
            s.registrations.push(r);
        }
    }
    if s.registrations.len() > MAX_REGISTRATIONS {
        return Err("too many registrations".into());
    }
    Ok(s)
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
            _state: State<'static>,
        ) -> Result<StateSummary<'static>, ContractError> {
            Ok(StateSummary::from(Vec::new()))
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
    fn registrations_need_a_badge_and_the_app_key() {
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
        let delta = MetaDelta {
            config: None,
            registrations: vec![person(false)],
        };
        assert!(merge(Some(s.clone()), delta, &params, &issuers).is_err());

        // Another portal's meta contract does not accept it.
        let elsewhere = meta_params(&bridge.verifying_key(), "/v1/contract/web/Other/");
        assert!(check_registration(&person(true), &elsewhere, &issuers).is_err());
    }
}
