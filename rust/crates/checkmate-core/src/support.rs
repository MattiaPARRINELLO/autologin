//! Regles du paquet de support : redaction et liste blanche de l'archive.
//!
//! Port de `support.py`. L'archive ne contient que trois fichiers nommes et les
//! traces de diagnostic sous `diagnostics/`. Tout mot de passe, cookie ou
//! signature est exclu avant l'ecriture. L'extrait de journal couvre le fichier
//! courant et ses cinq archives de rotation.

/// Nombre maximal de lignes de journal jointes.
///
/// La valeur couvre plus de sept jours de cycles quotidiens et plusieurs
/// confirmations multilignes : le paquet du 4 decembre s'arretait au
/// 30 novembre avec 400 lignes.
pub const MAX_LOG_LINES: usize = 3000;
/// Taille maximale de `logs.txt`, saut de ligne final compris.
///
/// Le plafond de 512 Kio borne la place des logs dans l'archive, meme quand
/// les six fichiers de rotation sont presque pleins.
pub const MAX_LOG_BYTES: usize = 512 * 1024;
/// Nombre d'archives de rotation prises en charge (`.1` a `.5`).
pub const LOG_BACKUPS: u32 = 5;
/// Taille maximale des diagnostics joints.
pub const MAX_DIAGNOSTIC_BYTES: u64 = 5_000_000;
/// Resume lisible.
pub const ARCHIVE_SUMMARY: &str = "diagnostic.txt";
/// Configuration sans secrets au format TOML.
pub const ARCHIVE_CONFIG: &str = "config-sans-secrets.toml";
/// Extrait du journal redige.
pub const ARCHIVE_LOGS: &str = "logs.txt";
/// Prefixe des traces de signature.
pub const ARCHIVE_DIAGNOSTICS: &str = "diagnostics/";
/// Marqueur de redaction.
pub const REDACTED: &str = "[ligne masquee]";

/// Prefixe du message signe par le canal d'assistance.
pub const CANONICAL_PREFIX: &str = "v1";
/// Duree de vie maximale d'une commande, en secondes.
pub const MAX_COMMAND_TTL_SECONDS: i64 = 24 * 60 * 60;
/// Tolerance d'horloge pour une commande emise dans le futur, en secondes.
pub const CLOCK_SKEW_SECONDS: i64 = 5 * 60;
/// Taille maximale d'une archive de journaux acceptee par le serveur.
pub const MAX_LOG_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
/// Magie de l'enveloppe chiffree des journaux.
pub const LOG_ENVELOPE_MAGIC: &[u8; 5] = b"CKME1";
/// Longueur du nonce AES-256-GCM.
pub const LOG_NONCE_BYTES: usize = 12;

/// Cle publique de signature ML-DSA-65, encodee en hexadecimal.
///
/// La release officielle l'embarque a la compilation. Une valeur vide rend le
/// canal inutilisable : aucune commande ne peut alors etre verifiee. La cle
/// privee correspondante reste hors du depot.
pub const DEFAULT_SIGN_PUBKEY_HEX: &str = match option_env!("CHECKMATE_SUPPORT_SIGN_PUBKEY") {
    Some(value) => value,
    None => "",
};

/// Cle publique de chiffrement des journaux ML-KEM-768, en hexadecimal.
///
/// Meme regle que la cle de signature : surchargeable a la compilation par
/// `CHECKMATE_SUPPORT_LOG_PUBKEY`, vide tant que la release ne l'embarque pas.
pub const DEFAULT_LOG_PUBKEY_HEX: &str = match option_env!("CHECKMATE_SUPPORT_LOG_PUBKEY") {
    Some(value) => value,
    None => "",
};

/// Actions autorisees du canal d'assistance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandAction {
    /// Construire et deposer l'archive de support.
    Logs,
    /// Lancer une mise a jour silencieuse.
    Update,
    /// Demander l'arret propre du moteur.
    Restart,
    /// Renvoyer un diagnostic court, sans archive.
    Diagnostic,
    /// Interroger CESAR et verifier le calendrier et l'emargement.
    Probe,
    /// Recharger les selecteurs CESAR distants dans le cache.
    Selectors,
    /// Effacer la session CESAR pour forcer une reconnexion.
    Session,
    /// Activer ou desactiver le demarrage automatique.
    Autostart,
    /// Activer le journal de debogage pendant quelques minutes.
    Debug,
    /// Verifier ou installer le Chromium epingle.
    Browser,
}

impl CommandAction {
    /// Nom filaire de l'action.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Update => "update",
            Self::Restart => "restart",
            Self::Diagnostic => "diagnostic",
            Self::Probe => "probe",
            Self::Selectors => "selectors",
            Self::Session => "session",
            Self::Autostart => "autostart",
            Self::Debug => "debug",
            Self::Browser => "browser",
        }
    }

    /// Analyse une action recue, en refusant tout le reste.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "logs" => Some(Self::Logs),
            "update" => Some(Self::Update),
            "restart" => Some(Self::Restart),
            "diagnostic" => Some(Self::Diagnostic),
            "probe" => Some(Self::Probe),
            "selectors" => Some(Self::Selectors),
            "session" => Some(Self::Session),
            "autostart" => Some(Self::Autostart),
            "debug" => Some(Self::Debug),
            "browser" => Some(Self::Browser),
            _ => None,
        }
    }
}

/// Commande signee, telle qu'elle arrive du serveur.
///
/// Les horodatages sont des entiers Unix en secondes, comme les stocke et les
/// renvoie le collecteur. Les chaines numeriques restent acceptees pour ne pas
/// casser une reponse ancienne.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedCommand {
    pub id: String,
    pub action: String,
    #[serde(deserialize_with = "deserialize_timestamp")]
    pub issued_at: i64,
    #[serde(deserialize_with = "deserialize_timestamp")]
    pub expires_at: i64,
    pub nonce: String,
    /// Parametres structures de l'action, signes avec le reste.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
    pub signature: String,
}

impl SignedCommand {
    /// Action reconnue, ou erreur si elle est hors contrat.
    pub fn action(&self) -> Result<CommandAction, SupportError> {
        CommandAction::parse(&self.action).ok_or(SupportError::UnknownAction)
    }

    /// Message canonique UTF-8 signe par le serveur.
    ///
    /// Une commande sans parametres garde le format `v1`, donc reste valide
    /// pour un client plus ancien. Des parametres passent en `v2` : un client
    /// qui ne les comprend pas refuse la signature au lieu d'executer une
    /// action partiellement interpretee.
    #[must_use]
    pub fn canonical_message(&self, install: &str) -> String {
        canonical_message_with_params(
            install,
            &self.id,
            &self.action,
            self.issued_at,
            self.expires_at,
            &self.nonce,
            self.params.as_ref(),
        )
    }

    /// Corps JSON envoye au collecteur.
    ///
    /// Le collecteur refuse une commande sans `install` : l'installation fait
    /// partie du message signe mais pas de la reponse qui la livre.
    #[must_use]
    pub fn envelope(&self, install: &str) -> serde_json::Value {
        let mut envelope = serde_json::json!({
            "install": install,
            "id": self.id,
            "action": self.action,
            "issuedAt": self.issued_at,
            "expiresAt": self.expires_at,
            "nonce": self.nonce,
            "signature": self.signature,
        });
        if let (Some(params), Some(object)) = (self.params.as_ref(), envelope.as_object_mut()) {
            object.insert("params".to_owned(), params.clone());
        }
        envelope
    }
}

/// Deserialise un horodatage Unix, entier JSON ou chaine numerique.
fn deserialize_timestamp<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error, Visitor};
    struct TimestampVisitor;

    impl Visitor<'_> for TimestampVisitor {
        type Value = i64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("un horodatage Unix en secondes")
        }

        fn visit_i64<E: Error>(self, value: i64) -> Result<Self::Value, E> {
            Ok(value)
        }

        fn visit_u64<E: Error>(self, value: u64) -> Result<Self::Value, E> {
            i64::try_from(value).map_err(|_| E::custom("horodatage hors bornes"))
        }

        fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
            value
                .parse::<i64>()
                .map_err(|_| E::custom("horodatage non entier"))
        }
    }

    deserializer.deserialize_any(TimestampVisitor)
}

/// Message canonique du protocole, sans saut de ligne final.
#[must_use]
pub fn canonical_message(
    install: &str,
    id: &str,
    action: &str,
    issued_at: i64,
    expires_at: i64,
    nonce: &str,
) -> String {
    format!("{CANONICAL_PREFIX}\n{install}\n{id}\n{action}\n{issued_at}\n{expires_at}\n{nonce}")
}

/// Message canonique avec parametres.
///
/// Sans parametre utile (absent ou objet vide), le format reste `v1`. Sinon le
/// message passe en `v2` et se termine par le JSON compact des parametres :
/// `serde_json` trie les cles, donc la representation est stable.
#[must_use]
pub fn canonical_message_with_params(
    install: &str,
    id: &str,
    action: &str,
    issued_at: i64,
    expires_at: i64,
    nonce: &str,
    params: Option<&serde_json::Value>,
) -> String {
    let empty = params.is_none_or(|value| value.as_object().is_some_and(serde_json::Map::is_empty));
    if empty {
        return canonical_message(install, id, action, issued_at, expires_at, nonce);
    }
    let encoded = params
        .and_then(|value| serde_json::to_string(value).ok())
        .unwrap_or_else(|| "null".to_owned());
    format!("v2\n{install}\n{id}\n{action}\n{issued_at}\n{expires_at}\n{nonce}\n{encoded}")
}

/// Erreur du canal d'assistance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupportError {
    /// Aucune cle publique n'est embarquee dans ce binaire.
    MissingPublicKey,
    /// Cle ou signature hexadecimales illisibles ou de mauvaise taille.
    MalformedKey,
    /// Action hors contrat.
    UnknownAction,
    /// Signature ML-DSA-65 invalide.
    InvalidSignature,
    /// Horodatage illisible.
    InvalidTimestamp,
    /// Commande emise trop loin dans le futur.
    IssuedInFuture,
    /// La commande depasse la duree de vie de 24 h.
    TooLongLived,
    /// La commande est expiree.
    Expired,
    /// Enveloppe CKME1 illisible.
    InvalidEnvelope,
    /// Echec de dechiffrement (cle differente ou enveloppe alteree).
    DecryptionFailed,
}

impl std::fmt::Display for SupportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::MissingPublicKey => "cle publique d'assistance absente du binaire",
            Self::MalformedKey => "cle ou signature d'assistance illisible",
            Self::UnknownAction => "action d'assistance inconnue",
            Self::InvalidSignature => "signature d'assistance invalide",
            Self::InvalidTimestamp => "horodatage d'assistance illisible",
            Self::IssuedInFuture => "commande d'assistance emise dans le futur",
            Self::TooLongLived => "commande d'assistance de plus de 24 h",
            Self::Expired => "commande d'assistance expiree",
            Self::InvalidEnvelope => "enveloppe de journaux illisible",
            Self::DecryptionFailed => "dechiffrement des journaux impossible",
        };
        formatter.write_str(text)
    }
}

impl std::error::Error for SupportError {}

/// Verifie la signature, l'action et l'expiration d'une commande.
///
/// Rend l'action a executer. Une cle publique vide, une signature fausse, une
/// action inconnue, une commande emise dans le futur, une duree de vie
/// superieure a 24 h ou une commande expiree sont refusees.
pub fn verify_command(
    command: &SignedCommand,
    install: &str,
    verifying_key_hex: &str,
    now: time::OffsetDateTime,
) -> Result<CommandAction, SupportError> {
    let action = command.action()?;
    if verifying_key_hex.trim().is_empty() {
        return Err(SupportError::MissingPublicKey);
    }
    let issued = time::OffsetDateTime::from_unix_timestamp(command.issued_at)
        .map_err(|_| SupportError::InvalidTimestamp)?;
    let expires = time::OffsetDateTime::from_unix_timestamp(command.expires_at)
        .map_err(|_| SupportError::InvalidTimestamp)?;
    if expires <= issued {
        return Err(SupportError::InvalidTimestamp);
    }
    if (expires - issued).whole_seconds() > MAX_COMMAND_TTL_SECONDS {
        return Err(SupportError::TooLongLived);
    }
    if issued > now + time::Duration::seconds(CLOCK_SKEW_SECONDS) {
        return Err(SupportError::IssuedInFuture);
    }
    if now >= expires {
        return Err(SupportError::Expired);
    }
    let key_bytes = hex::decode(verifying_key_hex).map_err(|_| SupportError::MalformedKey)?;
    let encoded_key =
        ml_dsa::EncodedVerifyingKey::<ml_dsa::MlDsa65>::try_from(key_bytes.as_slice())
            .map_err(|_| SupportError::MalformedKey)?;
    let verifying_key = ml_dsa::VerifyingKey::<ml_dsa::MlDsa65>::decode(&encoded_key);
    let signature_bytes =
        hex::decode(&command.signature).map_err(|_| SupportError::MalformedKey)?;
    let encoded_signature =
        ml_dsa::EncodedSignature::<ml_dsa::MlDsa65>::try_from(signature_bytes.as_slice())
            .map_err(|_| SupportError::MalformedKey)?;
    let signature = ml_dsa::Signature::<ml_dsa::MlDsa65>::decode(&encoded_signature)
        .ok_or(SupportError::InvalidSignature)?;
    let message = command.canonical_message(install);
    ml_dsa::signature::Verifier::verify(&verifying_key, message.as_bytes(), &signature)
        .map_err(|_| SupportError::InvalidSignature)?;
    Ok(action)
}

/// Genere une paire ML-DSA-65 et rend `(graine privee, cle publique)`, en hex.
pub fn generate_signing_key() -> (String, String) {
    use ml_dsa::signature::Keypair;
    let signing = <ml_dsa::SigningKey<ml_dsa::MlDsa65> as ml_dsa::Generate>::generate();
    let seed = signing.to_seed();
    let public = signing.verifying_key().encode();
    (hex::encode(seed), hex::encode(public))
}

/// Signe un message canonique avec une graine ML-DSA-65, en hex.
pub fn sign_message(signing_seed_hex: &str, message: &str) -> Result<String, SupportError> {
    let seed_bytes = hex::decode(signing_seed_hex).map_err(|_| SupportError::MalformedKey)?;
    let seed =
        ml_dsa::Seed::try_from(seed_bytes.as_slice()).map_err(|_| SupportError::MalformedKey)?;
    let signing = ml_dsa::SigningKey::<ml_dsa::MlDsa65>::from_seed(&seed);
    let signature = ml_dsa::signature::Signer::sign(&signing, message.as_bytes());
    Ok(hex::encode(signature.encode()))
}

/// Genere une paire ML-KEM-768 et rend `(graine privee, cle publique)`, en hex.
pub fn generate_log_key() -> (String, String) {
    use ml_kem::{Kem, KeyExport};
    let (decapsulation, encapsulation) = ml_kem::MlKem768::generate_keypair();
    let seed = decapsulation.to_seed().expect("graine ML-KEM disponible");
    (hex::encode(seed), hex::encode(encapsulation.to_bytes()))
}

fn decapsulation_key(seed_hex: &str) -> Result<ml_kem::DecapsulationKey768, SupportError> {
    let seed_bytes = hex::decode(seed_hex).map_err(|_| SupportError::MalformedKey)?;
    let seed =
        ml_kem::Seed::try_from(seed_bytes.as_slice()).map_err(|_| SupportError::MalformedKey)?;
    Ok(ml_kem::DecapsulationKey768::from_seed(seed))
}

/// Chiffre une archive avec la cle publique de log et rend l'enveloppe CKME1.
///
/// Format : `CKME1`, longueur du chiffre KEM en u16 big-endian, chiffre KEM
/// ML-KEM-768, nonce AES-GCM de 12 octets, puis texte chiffre et etiquette.
pub fn encrypt_log(encapsulation_key_hex: &str, plaintext: &[u8]) -> Result<Vec<u8>, SupportError> {
    use aes_gcm::KeyInit;
    use aes_gcm::aead::{Aead, OsRng, rand_core::RngCore};
    use ml_kem::Encapsulate;
    let key_bytes = hex::decode(encapsulation_key_hex).map_err(|_| SupportError::MalformedKey)?;
    let key = ml_kem::Key::<ml_kem::EncapsulationKey768>::try_from(key_bytes.as_slice())
        .map_err(|_| SupportError::MalformedKey)?;
    let encapsulation =
        ml_kem::EncapsulationKey768::new(&key).map_err(|_| SupportError::MalformedKey)?;
    let (ciphertext, shared) = encapsulation.encapsulate();
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(shared.as_slice())
        .map_err(|_| SupportError::MalformedKey)?;
    let mut nonce = [0_u8; LOG_NONCE_BYTES];
    OsRng.fill_bytes(&mut nonce);
    let sealed = cipher
        .encrypt(aes_gcm::Nonce::from_slice(&nonce), plaintext)
        .map_err(|_| SupportError::DecryptionFailed)?;
    let length = u16::try_from(ciphertext.len()).map_err(|_| SupportError::InvalidEnvelope)?;
    let mut envelope = Vec::with_capacity(5 + 2 + ciphertext.len() + nonce.len() + sealed.len());
    envelope.extend_from_slice(LOG_ENVELOPE_MAGIC);
    envelope.extend_from_slice(&length.to_be_bytes());
    envelope.extend_from_slice(&ciphertext);
    envelope.extend_from_slice(&nonce);
    envelope.extend_from_slice(&sealed);
    Ok(envelope)
}

/// Dechiffre une enveloppe CKME1 avec la graine privee ML-KEM-768, en hex.
pub fn decrypt_log(decapsulation_seed_hex: &str, envelope: &[u8]) -> Result<Vec<u8>, SupportError> {
    use aes_gcm::KeyInit;
    use aes_gcm::aead::Aead;
    use ml_kem::Decapsulate;
    if envelope.len() < LOG_ENVELOPE_MAGIC.len() + 2 {
        return Err(SupportError::InvalidEnvelope);
    }
    if &envelope[..LOG_ENVELOPE_MAGIC.len()] != LOG_ENVELOPE_MAGIC {
        return Err(SupportError::InvalidEnvelope);
    }
    let length_offset = LOG_ENVELOPE_MAGIC.len();
    let ciphertext_len = usize::from(u16::from_be_bytes([
        envelope[length_offset],
        envelope[length_offset + 1],
    ]));
    let ciphertext_start = length_offset + 2;
    let ciphertext_end = ciphertext_start + ciphertext_len;
    let nonce_end = ciphertext_end + LOG_NONCE_BYTES;
    if envelope.len() <= nonce_end {
        return Err(SupportError::InvalidEnvelope);
    }
    let decapsulation = decapsulation_key(decapsulation_seed_hex)?;
    let shared = decapsulation
        .decapsulate_slice(&envelope[ciphertext_start..ciphertext_end])
        .map_err(|_| SupportError::InvalidEnvelope)?;
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(shared.as_slice())
        .map_err(|_| SupportError::MalformedKey)?;
    let nonce = aes_gcm::Nonce::from_slice(&envelope[ciphertext_end..nonce_end]);
    cipher
        .decrypt(nonce, &envelope[nonce_end..])
        .map_err(|_| SupportError::DecryptionFailed)
}

/// Vrai si la ligne contient un marqueur de secret.
#[must_use]
pub fn contains_secret(line: &str) -> bool {
    let lowered = line.to_lowercase();
    ["password", "passwd", "mot de passe"]
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// Remplace une ligne sensible par un marqueur.
#[must_use]
pub fn redact_line(line: &str) -> &str {
    if contains_secret(line) {
        REDACTED
    } else {
        line
    }
}

/// Redige un texte ligne par ligne.
#[must_use]
pub fn redact(text: &str) -> String {
    text.lines().map(redact_line).collect::<Vec<_>>().join("\n")
}

/// Garde les dernieres lignes utiles avant redaction.
///
/// L'extrait est borne a la fois en nombre de lignes et en octets, en
/// conservant toujours les lignes les plus recentes.
#[must_use]
pub fn log_tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(MAX_LOG_LINES);
    let selected = lines[start..].join("\n");
    // L'archive ajoute un saut de ligne final : le reserver dans le plafond.
    bound_bytes(&redact(&selected), MAX_LOG_BYTES.saturating_sub(1))
}

/// Garde les dernieres lignes completes sous le plafond d'octets.
///
/// Le plafond s'applique au texte deja redige : une ligne courte avant
/// redaction peut devenir plus longue (`passwd` vers `[ligne masquee]`).
fn bound_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0;
    for line in text.split_inclusive('\n').rev() {
        if bytes + line.len() > limit {
            break;
        }
        bytes += line.len();
        kept.push(line);
    }
    kept.reverse();
    kept.concat()
}

/// Nom d'archive identique a Python.
#[must_use]
pub fn bundle_name(stamp: &str) -> String {
    format!("checkmate-support-{stamp}.zip")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masque_les_lignes_sensibles() {
        let text = "démarrage\npassword=secret\nmot de passe: autre\nsurveillance";
        let redacted = redact(text);
        assert!(redacted.contains("[ligne masquee]"));
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("autre"));
        assert!(redacted.contains("surveillance"));
    }

    #[test]
    fn garde_les_dernieres_lignes() {
        let text = (0..5000)
            .map(|index| format!("ligne {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&text);
        assert_eq!(tail.lines().count(), MAX_LOG_LINES);
        assert!(tail.starts_with("ligne 2000"));
        assert!(tail.ends_with("ligne 4999"));
    }

    #[test]
    fn borne_l_extrait_en_octets() {
        let filler = "x".repeat(300);
        let text = (0..MAX_LOG_LINES)
            .map(|index| format!("ligne {index} {filler}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = log_tail(&text);
        assert!(tail.len() < MAX_LOG_BYTES);
        assert!(tail.ends_with(&format!("ligne {} {filler}", MAX_LOG_LINES - 1)));
    }

    #[test]
    fn borne_l_extrait_apres_redaction() {
        let mut text = "a".repeat(MAX_LOG_BYTES - 7);
        text.push_str("\npasswd");
        assert_eq!(text.len(), MAX_LOG_BYTES);
        let tail = log_tail(&text);
        assert!(tail.len() <= MAX_LOG_BYTES);
        assert!(tail.contains("ligne masquee"));
    }

    #[test]
    fn enveloppe_porte_l_installation() {
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-01T10:00:00Z"),
        );
        signed(&mut signed_command, &generate_signing_key().0);
        let payload = signed_command.envelope("install-1");
        assert_eq!(payload["install"], "install-1");
        assert_eq!(payload["id"], "cmd-1");
        assert_eq!(payload["issuedAt"], signed_command.issued_at);
        assert_eq!(payload["signature"], signed_command.signature);
    }

    #[test]
    fn nom_d_archive_stable() {
        assert_eq!(
            bundle_name("20260101-000000"),
            "checkmate-support-20260101-000000.zip"
        );
    }

    fn at(text: &str) -> i64 {
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
            .expect("instant")
            .unix_timestamp()
    }

    fn command(id: &str, action: &str, issued: i64, expires: i64) -> SignedCommand {
        SignedCommand {
            id: id.to_owned(),
            action: action.to_owned(),
            issued_at: issued,
            expires_at: expires,
            nonce: "abcdef".to_owned(),
            params: None,
            signature: String::new(),
        }
    }

    fn signed(command: &mut SignedCommand, seed: &str) {
        let message = command.canonical_message("install-1");
        command.signature = sign_message(seed, &message).expect("signature");
    }

    fn now() -> time::OffsetDateTime {
        time::OffsetDateTime::parse(
            "2026-01-01T10:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .expect("instant")
    }

    #[test]
    fn message_canonique_identique_au_contrat() {
        let issued = at("2026-01-01T09:00:00Z");
        let expires = at("2026-01-01T11:00:00Z");
        let message = canonical_message("install-1", "cmd-1", "logs", issued, expires, "nonce-1");
        assert_eq!(
            message,
            format!("v1\ninstall-1\ncmd-1\nlogs\n{issued}\n{expires}\nnonce-1")
        );
    }

    #[test]
    fn les_parametres_entrent_dans_le_message_signe() {
        let issued = at("2026-01-01T09:00:00Z");
        let expires = at("2026-01-01T11:00:00Z");
        let params = serde_json::json!({"minutes": 15});
        let message = canonical_message_with_params(
            "install-1",
            "cmd-1",
            "debug",
            issued,
            expires,
            "nonce-1",
            Some(&params),
        );
        assert_eq!(
            message,
            format!(
                "v2\ninstall-1\ncmd-1\ndebug\n{issued}\n{expires}\nnonce-1\n{{\"minutes\":15}}"
            )
        );
        assert_eq!(
            canonical_message_with_params(
                "install-1",
                "cmd-1",
                "logs",
                issued,
                expires,
                "nonce-1",
                Some(&serde_json::json!({})),
            ),
            canonical_message("install-1", "cmd-1", "logs", issued, expires, "nonce-1")
        );
    }

    #[test]
    fn l_enveloppe_porte_les_parametres() {
        let mut signed_command = command(
            "cmd-1",
            "debug",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-01T11:00:00Z"),
        );
        signed_command.params = Some(serde_json::json!({"minutes": 15}));
        signed(&mut signed_command, &generate_signing_key().0);
        let payload = signed_command.envelope("install-1");
        assert_eq!(payload["params"]["minutes"], 15);
        assert_eq!(payload["action"], "debug");
    }

    #[test]
    fn accepte_des_horodatages_entiers_et_chaines() {
        let issued = at("2026-01-01T09:00:00Z");
        let expires = at("2026-01-01T11:00:00Z");
        let body = format!(
            r#"{{"id":"c1","action":"logs","issuedAt":{issued},"expiresAt":{expires},"nonce":"n","signature":"s"}}"#
        );
        let parsed: SignedCommand = serde_json::from_str(&body).expect("entiers");
        assert_eq!(parsed.issued_at, issued);
        let body = format!(
            r#"{{"id":"c1","action":"logs","issuedAt":"{issued}","expiresAt":"{expires}","nonce":"n","signature":"s"}}"#
        );
        let parsed: SignedCommand = serde_json::from_str(&body).expect("chaines");
        assert_eq!(parsed.expires_at, expires);
    }

    #[test]
    fn accepte_une_signature_valide() {
        let (seed, public) = generate_signing_key();
        let mut signed_command = command(
            "cmd-1",
            "restart",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-01T11:00:00Z"),
        );
        signed(&mut signed_command, &seed);
        let action = verify_command(&signed_command, "install-1", &public, now()).expect("valide");
        assert_eq!(action, CommandAction::Restart);
    }

    #[test]
    fn refuse_une_commande_signee_pour_une_autre_installation() {
        let (seed, public) = generate_signing_key();
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-01T11:00:00Z"),
        );
        signed(&mut signed_command, &seed);
        assert_eq!(
            verify_command(&signed_command, "install-2", &public, now()),
            Err(SupportError::InvalidSignature)
        );
    }

    #[test]
    fn refuse_une_signature_invalide() {
        let (seed, public) = generate_signing_key();
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-01T11:00:00Z"),
        );
        signed(&mut signed_command, &seed);
        signed_command.action = "update".to_owned();
        assert_eq!(
            verify_command(&signed_command, "install-1", &public, now()),
            Err(SupportError::InvalidSignature)
        );
    }

    #[test]
    fn refuse_une_commande_expiree() {
        let (seed, public) = generate_signing_key();
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2025-12-31T09:00:00Z"),
            at("2025-12-31T11:00:00Z"),
        );
        signed(&mut signed_command, &seed);
        assert_eq!(
            verify_command(&signed_command, "install-1", &public, now()),
            Err(SupportError::Expired)
        );
    }

    #[test]
    fn refuse_une_commande_emise_dans_le_futur() {
        let (seed, public) = generate_signing_key();
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2026-01-01T10:10:00Z"),
            at("2026-01-01T11:00:00Z"),
        );
        signed(&mut signed_command, &seed);
        assert_eq!(
            verify_command(&signed_command, "install-1", &public, now()),
            Err(SupportError::IssuedInFuture)
        );
    }

    #[test]
    fn refuse_une_duree_de_vie_trop_longue() {
        let (seed, public) = generate_signing_key();
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-02T10:00:00Z"),
        );
        signed(&mut signed_command, &seed);
        assert_eq!(
            verify_command(&signed_command, "install-1", &public, now()),
            Err(SupportError::TooLongLived)
        );
    }

    #[test]
    fn refuse_une_cle_publique_absente() {
        let mut signed_command = command(
            "cmd-1",
            "logs",
            at("2026-01-01T09:00:00Z"),
            at("2026-01-01T11:00:00Z"),
        );
        signed_command.signature = "00".to_owned();
        assert_eq!(
            verify_command(&signed_command, "install-1", "", now()),
            Err(SupportError::MissingPublicKey)
        );
    }

    #[test]
    fn chiffre_et_dechiffre_les_journaux() {
        let (private, public) = generate_log_key();
        let plaintext = b"archive de support";
        let envelope = encrypt_log(&public, plaintext).expect("chiffrement");
        assert!(envelope.starts_with(b"CKME1"));
        let decrypted = decrypt_log(&private, &envelope).expect("dechiffrement");
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn refuse_une_enveloppe_alteree() {
        let (private, public) = generate_log_key();
        let mut envelope = encrypt_log(&public, b"archive").expect("chiffrement");
        let last = envelope.len() - 1;
        envelope[last] ^= 0xff;
        assert_eq!(
            decrypt_log(&private, &envelope),
            Err(SupportError::DecryptionFailed)
        );
    }

    #[test]
    fn refuse_une_enveloppe_sans_magie() {
        let (private, _) = generate_log_key();
        assert_eq!(
            decrypt_log(&private, b"pas une enveloppe"),
            Err(SupportError::InvalidEnvelope)
        );
    }
}
