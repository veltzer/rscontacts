use google_people1::api::ListConnectionsResponse;
use google_people1::{FieldMask, PeopleService};
use std::fmt::Write as _;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::pass::{Entries, Pass, TokenBackend, choose_token_backend, load_secret};

/// Pause after every write to the People API, to stay inside its quota.
pub const MUTATE_DELAY: Duration = Duration::from_millis(500);

static TRANSPORT_ERRORS: AtomicBool = AtomicBool::new(false);
const MAX_RETRIES: u32 = 3;
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Turn on or off the message printed when a transient API error is retried.
pub fn set_transport_errors(enabled: bool) {
    TRANSPORT_ERRORS.store(enabled, Ordering::Relaxed);
}

const fn is_transient_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// Retry an API call on transient HTTP errors (429, 502, 503, 504).
///
/// The closure must rebuild the request each time since `.doit()` consumes the builder.
/// The error is boxed because `google_people1::Error` is large (>128 bytes)
/// and would otherwise bloat every `Result` this returns.
///
/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub async fn retry_api<F, Fut, T>(mut make_request: F) -> Result<T, Box<google_people1::Error>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, google_people1::Error>>,
{
    let verbose = TRANSPORT_ERRORS.load(Ordering::Relaxed);
    for attempt in 0..=MAX_RETRIES {
        let result = tokio::time::timeout(REQUEST_TIMEOUT, make_request()).await;
        match result {
            Err(_elapsed) => {
                if attempt < MAX_RETRIES {
                    let delay = RETRY_DELAYS[attempt as usize];
                    if verbose {
                        eprintln!(
                            "  [transport] request timed out after {}s - retrying in {}s (attempt {}/{})",
                            REQUEST_TIMEOUT.as_secs(),
                            delay.as_secs(),
                            attempt + 1,
                            MAX_RETRIES
                        );
                    }
                    tokio::time::sleep(delay).await;
                } else {
                    return Err(Box::new(google_people1::Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "request timed out after {}s (exhausted all retries)",
                            REQUEST_TIMEOUT.as_secs()
                        ),
                    ))));
                }
            }
            Ok(Ok(val)) => return Ok(val),
            Ok(Err(google_people1::Error::Failure(ref resp)))
                if attempt < MAX_RETRIES && is_transient_status(resp.status().as_u16()) =>
            {
                let status = resp.status();
                let delay = RETRY_DELAYS[attempt as usize];
                if verbose {
                    eprintln!(
                        "  [transport] HTTP {} - retrying in {}s (attempt {}/{})",
                        status,
                        delay.as_secs(),
                        attempt + 1,
                        MAX_RETRIES
                    );
                }
                tokio::time::sleep(delay).await;
            }
            Ok(Err(e)) => return Err(Box::new(e)),
        }
    }
    unreachable!()
}

/// Convenience macro to wrap a `.doit().await` call with retry logic.
///
/// The expression must be a builder chain ending before `.doit()`.
/// It is re-evaluated on each retry, so it must not consume owned values
/// that aren't recreated (use `.clone()` for owned parameters).
///
/// Usage: `doit_retry!(hub.people().connections_list("people/me").person_fields(mask))`
#[macro_export]
macro_rules! doit_retry {
    ($expr:expr) => {
        $crate::helpers::retry_api(|| async { $expr.doit().await }).await
    };
}
/// The labels offered when a phone number has none.
pub const PHONE_LABEL_OPTIONS: &[&str] = &["mobile", "home", "work", "main", "other"];

/// The contents of `config.toml`.
#[derive(serde::Deserialize, Default, Debug)]
pub struct Config {
    /// The `[pass]` table: which pass entries hold the credentials.
    #[serde(default)]
    pub pass: crate::pass::PassConfig,
    /// The `[check-all]` table.
    #[serde(default, rename = "check-all")]
    pub check_all: CheckAllConfig,
    /// The `[check-contact-given-name-regexp]` table.
    #[serde(default, rename = "check-contact-given-name-regexp")]
    pub check_contact_given_name_regexp: NameRegexpConfig,
    /// The `[check-contact-family-name-regexp]` table.
    #[serde(default, rename = "check-contact-family-name-regexp")]
    pub check_contact_family_name_regexp: NameRegexpConfig,
    /// The `[check-contact-suffix-regexp]` table.
    #[serde(default, rename = "check-contact-suffix-regexp")]
    pub check_contact_suffix_regexp: NameRegexpConfig,
    /// The `[check-contact-label-regexp]` table.
    #[serde(default, rename = "check-contact-label-regexp")]
    pub check_contact_label_regexp: NameRegexpConfig,
    /// The `[check-contact-name-is-company]` table.
    #[serde(default, rename = "check-contact-name-is-company")]
    pub check_contact_name_is_company: CompanyNamesConfig,
    /// The `[check-contact-given-name-known]` table.
    #[serde(default, rename = "check-contact-given-name-known")]
    pub check_contact_given_name_known: GivenNamesConfig,
}

/// Configuration of the known-given-name check.
#[derive(serde::Deserialize, Default, Debug)]
pub struct GivenNamesConfig {
    /// The given names accepted as known.
    #[serde(default)]
    pub names: Vec<String>,
}

/// Configuration of the name-is-a-company check.
#[derive(serde::Deserialize, Default, Debug)]
pub struct CompanyNamesConfig {
    /// The company names the check looks for.
    #[serde(default)]
    pub companies: Vec<String>,
}

/// Configuration of the `all-checks` command.
#[derive(serde::Deserialize, Default, Debug)]
pub struct CheckAllConfig {
    /// Names of the checks `all-checks` leaves out.
    #[serde(default)]
    pub skip: Vec<String>,
}

/// Configuration of one of the name regexp checks.
#[derive(serde::Deserialize, Default, Debug)]
pub struct NameRegexpConfig {
    /// The regular expression a value must match; no expression, no check.
    #[serde(default)]
    pub allow: Option<String>,
}

/// The path of `config.toml`.
#[must_use]
pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn load_config() -> Result<Config, BoxError> {
    let path = config_path();
    if !path.exists() {
        return Ok(Config::default());
    }
    let contents = std::fs::read_to_string(&path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    let config = toml::from_str(&contents)
        .map_err(|e| format!("failed to parse {}: {}", path.display(), e))?;
    Ok(config)
}

#[must_use]
/// # Panics
///
/// Panics if the home directory cannot be determined.
pub fn config_dir() -> PathBuf {
    let mut dir = dirs::home_dir().expect("Could not determine home directory");
    dir.push(".config");
    dir.push("rscontacts");
    std::fs::create_dir_all(&dir).expect("Could not create config directory");
    dir
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn credentials_path() -> Result<PathBuf, BoxError> {
    let path = config_dir().join("credentials.json");
    if !path.exists() {
        return Err(format!(
            "credentials.json not found at {}\nDownload OAuth2 credentials from Google Cloud Console and place them there.",
            path.display()
        ).into());
    }
    Ok(path)
}

/// The pass entry holding the OAuth client JSON unless `[pass]` overrides it.
pub const DEFAULT_PASS_OAUTH_CLIENT: &str = "gcp/veltzer-rscontacts-id/oauth-client";

/// The pass entry holding the token cache unless `[pass]` overrides it.
pub const DEFAULT_PASS_TOKEN: &str = "gcp/veltzer-rscontacts-id/token";

/// Read the OAuth client and decide where the token cache lives.
///
/// Both come from pass when the entries exist (see [`crate::pass`]) and fall
/// back to the files under `~/.config/rscontacts` otherwise.
///
/// # Errors
///
/// Returns an error if neither pass nor the credentials file has a valid OAuth client.
pub async fn resolve_auth() -> Result<(yup_oauth2::ApplicationSecret, TokenBackend), BoxError> {
    let config = load_config().unwrap_or_default();
    let pass = Pass::new();
    let entries = Entries::new(DEFAULT_PASS_OAUTH_CLIENT, DEFAULT_PASS_TOKEN, &config.pass);
    let (secret, from_pass) = load_secret(&pass, &entries, || {
        credentials_path().map_err(std::io::Error::other)
    })
    .await?;
    let backend = choose_token_backend(&pass, &entries, from_pass, &token_cache_path());
    Ok((secret, backend))
}

/// The path of the plaintext token cache, `token_cache.json`.
#[must_use]
pub fn token_cache_path() -> PathBuf {
    config_dir().join("token_cache.json")
}

/// Whether `email` has the shape `local@domain.tld`. A syntax check only.
#[must_use]
pub fn is_valid_email(email: &str) -> bool {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some((local, domain)) = trimmed.rsplit_once('@') else {
        return false;
    };
    if local.is_empty() || domain.is_empty() {
        return false;
    }
    if !domain.contains('.') {
        return false;
    }
    let tld = domain.rsplit('.').next().unwrap_or("");
    if tld.len() < 2 {
        return false;
    }
    true
}

/// The label of a phone number (`mobile`, `home`, ...), or `""` when it has none.
#[must_use]
pub fn get_phone_label(pn: &google_people1::api::PhoneNumber) -> &str {
    pn.formatted_type
        .as_deref()
        .or(pn.type_.as_deref())
        .unwrap_or("")
}

/// The label of an email address (`home`, `work`, ...), or `""` when it has none.
#[must_use]
pub fn get_email_label(e: &google_people1::api::EmailAddress) -> &str {
    e.formatted_type
        .as_deref()
        .or(e.type_.as_deref())
        .unwrap_or("")
}

/// The values that occur more than once, one entry for each repeat.
#[must_use]
pub fn find_duplicates<'a>(values: &[&'a str]) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    values
        .iter()
        .filter(|v| !seen.insert(**v))
        .copied()
        .collect()
}

/// Whether the phone number carries a label.
#[must_use]
pub fn phone_has_type(pn: &google_people1::api::PhoneNumber) -> bool {
    !pn.type_.as_deref().unwrap_or("").is_empty()
        || !pn.formatted_type.as_deref().unwrap_or("").is_empty()
}

/// Whether `phone` is a plain number that can be reformatted: more than three digits, no letters, not a `*` service code.
#[must_use]
pub fn is_fixable_phone(phone: &str) -> bool {
    let trimmed = phone.trim();
    let digits = trimmed.chars().filter(char::is_ascii_digit);
    !trimmed.is_empty()
        && !trimmed.contains(|c: char| c.is_alphabetic())
        && !trimmed.starts_with('*')
        && digits.count() > 3
}

/// Whether `phone` starts with `+` or `00`.
#[must_use]
pub fn has_country_code(phone: &str) -> bool {
    let trimmed = phone.trim();
    trimmed.starts_with('+') || trimmed.starts_with("00")
}

/// `phone` with `+country` in front, a leading `0` dropped.
#[must_use]
pub fn add_country_code(phone: &str, country: &str) -> String {
    let trimmed = phone.trim();
    let without_leading_zero = trimmed.strip_prefix('0').unwrap_or(trimmed);
    format!("+{country}{without_leading_zero}")
}

/// Whether `phone` is in the one accepted form, `+<country code>-<digits>`, with a known country code.
pub fn is_correct_phone_format(phone: &str) -> bool {
    let trimmed = phone.trim();
    if !trimmed.starts_with('+') {
        return false;
    }
    let rest = &trimmed[1..];
    let Some(dash_pos) = rest.find('-') else {
        return false;
    };
    let cc = &rest[..dash_pos];
    let number = &rest[dash_pos + 1..];
    !cc.is_empty()
        && cc.chars().all(|c| c.is_ascii_digit())
        && COUNTRY_CODE_SET.contains(cc)
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
        && !rest[dash_pos + 1..].contains('-')
}

static COUNTRY_CODE_SET: LazyLock<std::collections::HashSet<&'static str>> =
    LazyLock::new(|| COUNTRY_CODES.iter().copied().collect());

/// Every country calling code, without the `+`.
pub const COUNTRY_CODES: &[&str] = &[
    "1", "7", "20", "27", "30", "31", "32", "33", "34", "36", "39", "40", "41", "43", "44", "45",
    "46", "47", "48", "49", "51", "52", "53", "54", "55", "56", "57", "58", "60", "61", "62", "63",
    "64", "65", "66", "81", "82", "84", "86", "90", "91", "92", "93", "94", "95", "98", "212",
    "213", "216", "218", "220", "221", "222", "223", "224", "225", "226", "229", "230", "231",
    "232", "233", "234", "235", "236", "238", "239", "240", "241", "242", "243", "244", "245",
    "246", "247", "248", "249", "250", "251", "252", "253", "254", "255", "256", "257", "258",
    "260", "262", "263", "264", "265", "266", "267", "268", "269", "290", "297", "298", "299",
    "350", "351", "352", "353", "354", "355", "356", "357", "358", "359", "370", "371", "372",
    "373", "374", "375", "376", "377", "378", "379", "380", "381", "382", "385", "386", "387",
    "388", "389", "420", "423", "500", "501", "502", "503", "504", "505", "506", "507", "508",
    "509", "590", "591", "592", "593", "594", "595", "596", "597", "598", "599", "672", "673",
    "674", "675", "676", "677", "678", "679", "680", "681", "682", "683", "684", "685", "686",
    "687", "688", "689", "690", "691", "692", "800", "808", "850", "852", "853", "855", "856",
    "870", "878", "880", "881", "882", "883", "886", "888", "891", "900", "960", "961", "962",
    "963", "964", "965", "966", "967", "968", "970", "971", "972", "973", "974", "975", "976",
    "977", "979", "992", "993", "994", "995", "996", "998",
];

/// Map from phone country code (digits only, no +) to country name.
/// Used by `check-phone-country-label` to determine the expected `country:<Name>` label.
pub static COUNTRY_CODE_TO_NAME: LazyLock<std::collections::HashMap<&'static str, &'static str>> =
    LazyLock::new(|| {
        [
            ("1", "USA"),
            ("7", "Russia"),
            ("20", "Egypt"),
            ("27", "South Africa"),
            ("30", "Greece"),
            ("31", "Netherlands"),
            ("32", "Belgium"),
            ("33", "France"),
            ("34", "Spain"),
            ("36", "Hungary"),
            ("39", "Italy"),
            ("40", "Romania"),
            ("41", "Switzerland"),
            ("43", "Austria"),
            ("44", "UK"),
            ("45", "Denmark"),
            ("46", "Sweden"),
            ("47", "Norway"),
            ("48", "Poland"),
            ("49", "Germany"),
            ("51", "Peru"),
            ("52", "Mexico"),
            ("53", "Cuba"),
            ("54", "Argentina"),
            ("55", "Brazil"),
            ("56", "Chile"),
            ("57", "Colombia"),
            ("58", "Venezuela"),
            ("60", "Malaysia"),
            ("61", "Australia"),
            ("62", "Indonesia"),
            ("63", "Philippines"),
            ("64", "New Zealand"),
            ("65", "Singapore"),
            ("66", "Thailand"),
            ("81", "Japan"),
            ("82", "South Korea"),
            ("84", "Vietnam"),
            ("86", "China"),
            ("90", "Turkey"),
            ("91", "India"),
            ("92", "Pakistan"),
            ("93", "Afghanistan"),
            ("94", "Sri Lanka"),
            ("95", "Myanmar"),
            ("98", "Iran"),
            ("212", "Morocco"),
            ("213", "Algeria"),
            ("216", "Tunisia"),
            ("218", "Libya"),
            ("220", "Gambia"),
            ("221", "Senegal"),
            ("222", "Mauritania"),
            ("223", "Mali"),
            ("224", "Guinea"),
            ("225", "Ivory Coast"),
            ("226", "Burkina Faso"),
            ("229", "Benin"),
            ("230", "Mauritius"),
            ("231", "Liberia"),
            ("232", "Sierra Leone"),
            ("233", "Ghana"),
            ("234", "Nigeria"),
            ("235", "Chad"),
            ("236", "Central African Republic"),
            ("238", "Cape Verde"),
            ("239", "Sao Tome"),
            ("240", "Equatorial Guinea"),
            ("241", "Gabon"),
            ("242", "Congo"),
            ("243", "DR Congo"),
            ("244", "Angola"),
            ("245", "Guinea-Bissau"),
            ("246", "Diego Garcia"),
            ("247", "Ascension Island"),
            ("248", "Seychelles"),
            ("249", "Sudan"),
            ("250", "Rwanda"),
            ("251", "Ethiopia"),
            ("252", "Somalia"),
            ("253", "Djibouti"),
            ("254", "Kenya"),
            ("255", "Tanzania"),
            ("256", "Uganda"),
            ("257", "Burundi"),
            ("258", "Mozambique"),
            ("260", "Zambia"),
            ("262", "Reunion"),
            ("263", "Zimbabwe"),
            ("264", "Namibia"),
            ("265", "Malawi"),
            ("266", "Lesotho"),
            ("267", "Botswana"),
            ("268", "Eswatini"),
            ("269", "Comoros"),
            ("290", "Saint Helena"),
            ("297", "Aruba"),
            ("298", "Faroe Islands"),
            ("299", "Greenland"),
            ("350", "Gibraltar"),
            ("351", "Portugal"),
            ("352", "Luxembourg"),
            ("353", "Ireland"),
            ("354", "Iceland"),
            ("355", "Albania"),
            ("356", "Malta"),
            ("357", "Cyprus"),
            ("358", "Finland"),
            ("359", "Bulgaria"),
            ("370", "Lithuania"),
            ("371", "Latvia"),
            ("372", "Estonia"),
            ("373", "Moldova"),
            ("374", "Armenia"),
            ("375", "Belarus"),
            ("376", "Andorra"),
            ("377", "Monaco"),
            ("378", "San Marino"),
            ("379", "Vatican"),
            ("380", "Ukraine"),
            ("381", "Serbia"),
            ("382", "Montenegro"),
            ("385", "Croatia"),
            ("386", "Slovenia"),
            ("387", "Bosnia"),
            ("388", "EU"),
            ("389", "North Macedonia"),
            ("420", "Czech Republic"),
            ("423", "Liechtenstein"),
            ("500", "Falkland Islands"),
            ("501", "Belize"),
            ("502", "Guatemala"),
            ("503", "El Salvador"),
            ("504", "Honduras"),
            ("505", "Nicaragua"),
            ("506", "Costa Rica"),
            ("507", "Panama"),
            ("508", "Saint Pierre"),
            ("509", "Haiti"),
            ("590", "Guadeloupe"),
            ("591", "Bolivia"),
            ("592", "Guyana"),
            ("593", "Ecuador"),
            ("594", "French Guiana"),
            ("595", "Paraguay"),
            ("596", "Martinique"),
            ("597", "Suriname"),
            ("598", "Uruguay"),
            ("599", "Curacao"),
            ("672", "Norfolk Island"),
            ("673", "Brunei"),
            ("674", "Nauru"),
            ("675", "Papua New Guinea"),
            ("676", "Tonga"),
            ("677", "Solomon Islands"),
            ("678", "Vanuatu"),
            ("679", "Fiji"),
            ("680", "Palau"),
            ("681", "Wallis and Futuna"),
            ("682", "Cook Islands"),
            ("683", "Niue"),
            ("684", "American Samoa"),
            ("685", "Samoa"),
            ("686", "Kiribati"),
            ("687", "New Caledonia"),
            ("688", "Tuvalu"),
            ("689", "French Polynesia"),
            ("690", "Tokelau"),
            ("691", "Micronesia"),
            ("692", "Marshall Islands"),
            ("800", "International Freephone"),
            ("808", "Shared Cost"),
            ("850", "North Korea"),
            ("852", "Hong Kong"),
            ("853", "Macau"),
            ("855", "Cambodia"),
            ("856", "Laos"),
            ("870", "Inmarsat"),
            ("878", "Universal Personal"),
            ("880", "Bangladesh"),
            ("881", "Global Mobile Satellite"),
            ("882", "International Networks"),
            ("883", "International Networks"),
            ("886", "Taiwan"),
            ("888", "Telecommunications for Disaster Relief"),
            ("891", "International"),
            ("900", "International Premium Rate"),
            ("960", "Maldives"),
            ("961", "Lebanon"),
            ("962", "Jordan"),
            ("963", "Syria"),
            ("964", "Iraq"),
            ("965", "Kuwait"),
            ("966", "Saudi Arabia"),
            ("967", "Yemen"),
            ("968", "Oman"),
            ("970", "Palestine"),
            ("971", "UAE"),
            ("972", "Israel"),
            ("973", "Bahrain"),
            ("974", "Qatar"),
            ("975", "Bhutan"),
            ("976", "Mongolia"),
            ("977", "Nepal"),
            ("979", "International Premium Rate"),
            ("992", "Tajikistan"),
            ("993", "Turkmenistan"),
            ("994", "Azerbaijan"),
            ("995", "Georgia"),
            ("996", "Kyrgyzstan"),
            ("998", "Uzbekistan"),
        ]
        .into_iter()
        .collect()
    });

/// Extract the country code digits from a phone number in +CC-NUMBER or +CCNUMBER format.
/// Returns None if the phone doesn't start with '+' or has no recognizable country code.
pub fn extract_country_code(phone: &str) -> Option<&'static str> {
    let trimmed = phone.trim();
    if !trimmed.starts_with('+') && !trimmed.starts_with("00") {
        return None;
    }
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
    let pure_digits = if trimmed.starts_with("00") {
        &digits[2..]
    } else {
        &digits[..]
    };
    let cc_len = detect_country_code(pure_digits)?;
    let cc = &pure_digits[..cc_len];
    // Return the static str from COUNTRY_CODE_TO_NAME keys
    COUNTRY_CODE_TO_NAME.get_key_value(cc).map(|(k, _)| *k)
}

/// Get the country name for a phone number, if it has a recognized country code.
pub fn phone_country_name(phone: &str) -> Option<&'static str> {
    let cc = extract_country_code(phone)?;
    COUNTRY_CODE_TO_NAME.get(cc).copied()
}

/// The length of the country calling code that `digits` starts with, longest match first, or `None`.
pub fn detect_country_code(digits: &str) -> Option<usize> {
    // Try longest match first (3 digits, then 2, then 1)
    for len in (1..=3).rev() {
        if digits.len() > len {
            let prefix = &digits[..len];
            if COUNTRY_CODE_SET.contains(prefix) {
                return Some(len);
            }
        }
    }
    None
}

/// `phone` rewritten as `+<country code>-<digits>`; `country` is used when the number has no known code of its own.
#[must_use]
pub fn fix_phone_format(phone: &str, country: &str) -> String {
    let trimmed = phone.trim();
    let has_plus = trimmed.starts_with('+');
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();

    if has_plus || trimmed.starts_with("00") {
        // Already has country code — extract it
        let pure_digits = if trimmed.starts_with("00") {
            &digits[2..]
        } else {
            &digits[..]
        };
        // Unknown country code: use the default.
        detect_country_code(pure_digits).map_or_else(
            || format!("+{country}-{pure_digits}"),
            |cc_len| format!("+{}-{}", &pure_digits[..cc_len], &pure_digits[cc_len..]),
        )
    } else {
        // No country code — add it, strip leading 0
        let without_zero = digits.strip_prefix('0').unwrap_or(&digits);
        format!("+{country}-{without_zero}")
    }
}

// --- API helper functions ---

/// The error type of the API layer: `Send + Sync` so futures that hold one
/// across an `.await` stay `Send`.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The People API client, over the HTTPS connector this tool builds.
pub type HubType =
    PeopleService<hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>>;

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub async fn fetch_all_contacts(
    hub: &HubType,
    fields: &[&str],
) -> Result<Vec<google_people1::api::Person>, BoxError> {
    let mut all: Vec<google_people1::api::Person> = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let (_response, result): (_, ListConnectionsResponse) = retry_api(|| {
            let mut req = hub
                .people()
                .connections_list("people/me")
                .person_fields(FieldMask::new::<&str>(fields))
                .clear_scopes()
                .add_scope(google_people1::api::Scope::Contact);
            if let Some(ref token) = page_token {
                req = req.page_token(token);
            }
            async { req.doit().await }
        })
        .await?;

        if let Some(connections) = result.connections {
            all.extend(connections);
        }

        page_token = result.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    Ok(all)
}

/// The contact's name as rscontacts prints it; empty when it has none.
#[must_use]
pub fn person_name(person: &google_people1::api::Person) -> String {
    let names = person.names.as_ref().and_then(|n| n.first());
    let given = names.and_then(|n| n.given_name.as_deref()).unwrap_or("");
    let family = names.and_then(|n| n.family_name.as_deref()).unwrap_or("");
    let suffix = names
        .and_then(|n| n.honorific_suffix.as_deref())
        .unwrap_or("");
    let company = person
        .organizations
        .as_ref()
        .and_then(|orgs| orgs.first())
        .and_then(|o| o.name.as_deref())
        .unwrap_or("");
    let mut name_parts = Vec::new();
    if !given.is_empty() {
        name_parts.push(given.to_string());
    }
    if !family.is_empty() {
        name_parts.push(family.to_string());
    }
    if !suffix.is_empty() {
        name_parts.push(suffix.to_string());
    }
    if !company.is_empty() {
        if name_parts.is_empty() {
            name_parts.push(company.to_string());
        } else {
            name_parts.push(format!("({company})"));
        }
    }
    name_parts.join(" ")
}

/// Returns given + family name only (no suffix, no company).
#[must_use]
pub fn person_base_name(person: &google_people1::api::Person) -> String {
    let names = person.names.as_ref().and_then(|n| n.first());
    let given = names.and_then(|n| n.given_name.as_deref()).unwrap_or("");
    let family = names.and_then(|n| n.family_name.as_deref()).unwrap_or("");
    let mut parts = Vec::new();
    if !given.is_empty() {
        parts.push(given);
    }
    if !family.is_empty() {
        parts.push(family);
    }
    parts.join(" ")
}

/// The name and organization fields of a person, as `key: value` parts.
fn name_and_org_parts(person: &google_people1::api::Person) -> Vec<String> {
    let names = person.names.as_ref().and_then(|n| n.first());
    let given = names.and_then(|n| n.given_name.as_deref()).unwrap_or("");
    let family = names.and_then(|n| n.family_name.as_deref()).unwrap_or("");
    let middle = names.and_then(|n| n.middle_name.as_deref()).unwrap_or("");
    let suffix = names
        .and_then(|n| n.honorific_suffix.as_deref())
        .unwrap_or("");
    let prefix_name = names
        .and_then(|n| n.honorific_prefix.as_deref())
        .unwrap_or("");
    let company = person
        .organizations
        .as_ref()
        .and_then(|orgs| orgs.first())
        .and_then(|o| o.name.as_deref())
        .unwrap_or("");
    let title = person
        .organizations
        .as_ref()
        .and_then(|orgs| orgs.first())
        .and_then(|o| o.title.as_deref())
        .unwrap_or("");
    let department = person
        .organizations
        .as_ref()
        .and_then(|orgs| orgs.first())
        .and_then(|o| o.department.as_deref())
        .unwrap_or("");

    let mut parts = Vec::new();
    if !prefix_name.is_empty() {
        parts.push(format!("prefix: {prefix_name}"));
    }
    if !given.is_empty() {
        parts.push(format!("given: {given}"));
    }
    if !middle.is_empty() {
        parts.push(format!("middle: {middle}"));
    }
    if !family.is_empty() {
        parts.push(format!("family: {family}"));
    }
    if !suffix.is_empty() {
        parts.push(format!("suffix: {suffix}"));
    }
    if !company.is_empty() {
        parts.push(format!("company: {company}"));
    }
    if !title.is_empty() {
        parts.push(format!("title: {title}"));
    }
    if !department.is_empty() {
        parts.push(format!("dept: {department}"));
    }
    parts
}

/// Format a person as a pipe-delimited line showing all non-empty fields.
///
/// This is the canonical way to display a contact — used by `list` and all checks.
/// `group_names` is optional; when provided, labels are included.
#[must_use]
pub fn format_person_line<S: std::hash::BuildHasher>(
    person: &google_people1::api::Person,
    group_names: Option<&std::collections::HashMap<String, String, S>>,
) -> String {
    let mut parts = name_and_org_parts(person);

    if let Some(nicknames) = &person.nicknames {
        for n in nicknames {
            if let Some(val) = &n.value {
                parts.push(format!("nickname: {val}"));
            }
        }
    }

    if let Some(email_addrs) = &person.email_addresses {
        for e in email_addrs {
            if let Some(val) = e.value.as_deref()
                && !val.is_empty()
            {
                let t = e
                    .formatted_type
                    .as_deref()
                    .or(e.type_.as_deref())
                    .unwrap_or("");
                if t.is_empty() {
                    parts.push(format!("email: {val}"));
                } else {
                    parts.push(format!("email: {val} [{t}]"));
                }
            }
        }
    }

    if let Some(phones) = &person.phone_numbers {
        for p in phones {
            if let Some(val) = p.value.as_deref()
                && !val.is_empty()
            {
                let t = p
                    .formatted_type
                    .as_deref()
                    .or(p.type_.as_deref())
                    .unwrap_or("");
                if t.is_empty() {
                    parts.push(format!("phone: {val}"));
                } else {
                    parts.push(format!("phone: {val} [{t}]"));
                }
            }
        }
    }

    if let Some(group_names) = group_names {
        let contact_labels = person_labels(person, group_names);
        if !contact_labels.is_empty() {
            parts.push(format!("labels: [{}]", contact_labels.join(", ")));
        }
    }

    if parts.is_empty() {
        "<no fields>".to_string()
    } else {
        parts.join(" | ")
    }
}

/// Like [`person_name`], but `<no name>` in place of an empty name.
#[must_use]
pub fn person_display_name(person: &google_people1::api::Person) -> String {
    let name = person_name(person);
    if name.is_empty() {
        "<no name>".to_string()
    } else {
        name
    }
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn get_resource_name(person: &google_people1::api::Person) -> Result<&str, String> {
    person.resource_name.as_deref().ok_or_else(|| {
        format!(
            "Contact missing resource name for \"{}\"",
            person_display_name(person)
        )
    })
}

/// Map each contact group's resource name to its display name.
#[must_use]
pub fn build_group_name_map(
    groups: &[google_people1::api::ContactGroup],
) -> std::collections::HashMap<String, String> {
    groups
        .iter()
        .filter_map(|g| {
            let rn = g.resource_name.as_deref()?;
            let name = g.name.as_deref()?;
            Some((rn.to_string(), name.to_string()))
        })
        .collect()
}

/// The names of the contact groups (labels) the contact belongs to.
#[must_use]
pub fn person_labels<S: std::hash::BuildHasher>(
    person: &google_people1::api::Person,
    group_names: &std::collections::HashMap<String, String, S>,
) -> Vec<String> {
    person
        .memberships
        .as_ref()
        .map(|memberships| {
            memberships
                .iter()
                .filter_map(|m| {
                    let rn = m
                        .contact_group_membership
                        .as_ref()?
                        .contact_group_resource_name
                        .as_deref()?;
                    if rn == "contactGroups/myContacts" {
                        return None;
                    }
                    group_names.get(rn).cloned()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub async fn update_phone_numbers<F>(
    hub: &HubType,
    person: &google_people1::api::Person,
    transform: F,
) -> Result<(), BoxError>
where
    F: Fn(&str) -> Option<String>,
{
    let resource_name = get_resource_name(person)?;

    let mut updated = person.clone();
    if let Some(ref mut nums) = updated.phone_numbers {
        for pn in nums.iter_mut() {
            if let Some(ref val) = pn.value
                && let Some(new_val) = transform(val)
            {
                pn.value = Some(new_val);
            }
        }
    }
    retry_api(|| {
        let req = hub
            .people()
            .update_contact(updated.clone(), resource_name)
            .update_person_fields(FieldMask::new::<&str>(&["phoneNumbers"]));
        async { req.doit().await }
    })
    .await?;
    eprintln!("  Fixed: {}", person_display_name(person));
    tokio::time::sleep(MUTATE_DELAY).await;
    Ok(())
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub async fn fetch_all_contact_groups(
    hub: &HubType,
) -> Result<Vec<google_people1::api::ContactGroup>, BoxError> {
    let mut all_groups: Vec<google_people1::api::ContactGroup> = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let (_response, result) = retry_api(|| {
            let mut req = hub
                .contact_groups()
                .list()
                .clear_scopes()
                .add_scope(google_people1::api::Scope::Contact);
            if let Some(ref token) = page_token {
                req = req.page_token(token);
            }
            async { req.doit().await }
        })
        .await?;
        if let Some(groups) = result.contact_groups {
            all_groups.extend(groups);
        }
        page_token = result.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    Ok(all_groups)
}

// --- Auth delegates ---

/// OAuth delegate for non-interactive use: fails instead of opening a browser.
pub struct NoInteractionDelegate;

impl yup_oauth2::authenticator_delegate::InstalledFlowDelegate for NoInteractionDelegate {
    fn present_user_url<'a>(
        &'a self,
        _url: &'a str,
        _need_code: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            Err("cached token is expired or revoked and cannot be refreshed without a browser. Run 'rscontacts auth --force'.".to_string())
        })
    }
}

/// OAuth delegate that sends the user to the consent page in a browser.
pub struct BrowserFlowDelegate;

impl yup_oauth2::authenticator_delegate::InstalledFlowDelegate for BrowserFlowDelegate {
    fn present_user_url<'a>(
        &'a self,
        url: &'a str,
        _need_code: bool,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            eprintln!("Opening your web browser to sign in to Google...");
            match open::that(url) {
                Ok(()) => {
                    eprintln!(
                        "Complete the authorization in the browser window that just opened.\n\
                         This command waits here until you approve access.\n\
                         If no browser window appeared, open this URL yourself:\n{url}"
                    );
                }
                Err(e) => {
                    eprintln!(
                        "Could not open the browser ({e}).\n\
                         Open this URL yourself and complete the authorization there:\n{url}\n\
                         This command waits here until you approve access."
                    );
                }
            }
            Ok(String::new())
        })
    }
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn build_connector() -> Result<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    BoxError,
> {
    Ok(hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(rustls::crypto::aws_lc_rs::default_provider())?
        .https_or_http()
        .enable_http1()
        .build())
}

/// Build an authenticator that never starts a browser sign-in.
///
/// A valid cached access token is used as is and an expired one is refreshed;
/// when that refresh fails, yup-oauth2 falls back to the installed flow, and
/// [`NoInteractionDelegate`] refuses it so the caller gets an error.
///
/// The return method must be `Interactive`: with `HTTPRedirect` yup-oauth2
/// ignores the delegate's refusal and waits forever for a browser callback,
/// so every command hung once the refresh token expired.
///
/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub async fn noninteractive_authenticator(
    secret: yup_oauth2::ApplicationSecret,
    backend: &TokenBackend,
) -> Result<yup_oauth2::authenticator::DefaultAuthenticator, BoxError> {
    let builder = yup_oauth2::InstalledFlowAuthenticator::builder(
        secret,
        yup_oauth2::InstalledFlowReturnMethod::Interactive,
    );
    let builder = match (backend.pass_storage(), backend) {
        (Some(storage), _) => builder.with_storage(Box::new(storage)),
        (None, TokenBackend::File(path)) => builder.persist_tokens_to_disk(path),
        (None, TokenBackend::Pass { .. }) => builder,
    };
    Ok(builder
        .flow_delegate(Box::new(NoInteractionDelegate))
        .build()
        .await?)
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub async fn build_hub() -> Result<HubType, BoxError> {
    let (secret, backend) = resolve_auth().await?;
    if !backend.exists() {
        return Err("not authenticated. Run 'rscontacts auth' first.".into());
    }

    let auth = noninteractive_authenticator(secret, &backend).await?;

    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(build_connector()?);

    Ok(PeopleService::new(client, auth))
}

// --- Prompt helpers ---

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn prompt_yes_no(message: &str) -> Result<bool, BoxError> {
    use std::io::Write;
    loop {
        eprint!("  {message} [y/n] ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        match input.trim().chars().next() {
            Some('y') => return Ok(true),
            Some('n') => return Ok(false),
            _ => eprintln!("  Invalid choice. Enter y or n."),
        }
    }
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn prompt_phone_label_fix(name: &str) -> Result<Option<String>, BoxError> {
    use std::io::Write;
    let options = PHONE_LABEL_OPTIONS;
    loop {
        eprint!("  Label for {name}'s phone? [m]obile/[h]ome/[w]ork/m[a]in/[o]ther/[s]kip: ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        match input.trim().chars().next() {
            Some('m') => return Ok(Some(options[0].to_string())),
            Some('h') => return Ok(Some(options[1].to_string())),
            Some('w') => return Ok(Some(options[2].to_string())),
            Some('a') => return Ok(Some(options[3].to_string())),
            Some('o') => return Ok(Some(options[4].to_string())),
            Some('s') => return Ok(None),
            _ => eprintln!("  Invalid choice. Enter m, h, w, a, o, or s."),
        }
    }
}

/// # Errors
///
/// Returns an error if reading the configuration, calling the Google People API, or writing output fails.
pub fn prompt_rename_label(name: &str) -> Result<Option<String>, BoxError> {
    use std::io::Write;
    loop {
        eprint!("  New name for \"{name}\" (or [s]kip): ");
        std::io::stderr().flush()?;
        let mut input = String::new();
        std::io::stdin().read_line(&mut input)?;
        let trimmed = input.trim();
        if trimmed.eq_ignore_ascii_case("s") {
            return Ok(None);
        }
        if trimmed.is_empty() {
            eprintln!("  Name cannot be empty.");
            continue;
        }
        if trimmed.contains(' ') {
            eprintln!("  Name must not contain spaces.");
            continue;
        }
        return Ok(Some(trimmed.to_string()));
    }
}

// --- Display helpers ---

/// Whether the contact is starred.
#[must_use]
pub fn is_starred(person: &google_people1::api::Person) -> bool {
    person.memberships.as_ref().is_some_and(|memberships| {
        memberships.iter().any(|m| {
            m.contact_group_membership.as_ref().is_some_and(|cgm| {
                cgm.contact_group_resource_name.as_deref() == Some("contactGroups/starred")
            })
        })
    })
}

/// System contact groups that should be ignored when checking if a contact has a label.
///
/// Google Contacts has two kinds of system contact groups:
/// - **Active:** `myContacts` (all contacts) and `starred` (starred contacts). These are
///   managed automatically and don't represent user-assigned labels.
/// - **Deprecated:** `family`, `friends`, `coworkers`, `chatBuddies`, `all`, `blocked`.
///   These were predefined by Google but are now deprecated in the People API. You can
///   remove contacts from them but **cannot add** new contacts to them (the API returns
///   400 Bad Request: "Cannot add contacts to deprecated system contact group"). They
///   still appear in the web UI but are not functional for labeling purposes. Users should
///   create their own user contact groups (e.g. "Family") instead.
///
/// None of these system groups count as real user-assigned labels.
pub const IGNORED_SYSTEM_GROUPS: &[&str] = &[
    "contactGroups/myContacts",
    "contactGroups/starred",
    "contactGroups/family",
    "contactGroups/friends",
    "contactGroups/coworkers",
    "contactGroups/chatBuddies",
    "contactGroups/all",
    "contactGroups/blocked",
];

/// Whether the contact has a label of the user's own, as opposed to Google's system groups.
#[must_use]
pub fn has_user_label(person: &google_people1::api::Person) -> bool {
    person.memberships.as_ref().is_some_and(|memberships| {
        memberships.iter().any(|m| {
            m.contact_group_membership.as_ref().is_some_and(|cgm| {
                let rn = cgm.contact_group_resource_name.as_deref().unwrap_or("");
                !rn.is_empty() && !IGNORED_SYSTEM_GROUPS.contains(&rn)
            })
        })
    })
}

fn google_phone_type_to_vcard(ptype: &str) -> &'static str {
    match ptype.to_lowercase().as_str() {
        "mobile" => "CELL",
        "home" => "HOME",
        "work" => "WORK",
        "homefax" | "home fax" => "HOME,FAX",
        "workfax" | "work fax" => "WORK,FAX",
        _ => "VOICE",
    }
}

fn google_email_type_to_vcard(etype: &str) -> &'static str {
    match etype.to_lowercase().as_str() {
        "home" => "HOME",
        "work" => "WORK",
        _ => "OTHER",
    }
}

fn google_address_type_to_vcard(atype: &str) -> &'static str {
    match atype.to_lowercase().as_str() {
        "home" => "HOME",
        "work" => "WORK",
        _ => "OTHER",
    }
}

/// The contact as a vCard, with the given `UID` and `REV` values.
#[must_use]
pub fn person_to_vcard(person: &google_people1::api::Person, uid: &str, rev: &str) -> String {
    let names = person.names.as_ref().and_then(|n| n.first());
    let given = names.and_then(|n| n.given_name.as_deref()).unwrap_or("");
    let family = names.and_then(|n| n.family_name.as_deref()).unwrap_or("");
    let full = person_display_name(person);
    let nickname = person
        .nicknames
        .as_ref()
        .and_then(|n| n.first())
        .and_then(|n| n.value.as_deref())
        .unwrap_or("");

    let mut vcard = String::new();
    vcard.push_str("BEGIN:VCARD\r\n");
    vcard.push_str("VERSION:3.0\r\n");
    let _ = write!(vcard, "UID:{uid}\r\n");
    let _ = write!(vcard, "REV:{rev}\r\n");
    let _ = write!(vcard, "FN:{full}\r\n");
    if !given.is_empty() || !family.is_empty() {
        let _ = write!(vcard, "N:{family};{given};;;\r\n");
    }
    if !nickname.is_empty() {
        let _ = write!(vcard, "NICKNAME:{nickname}\r\n");
    }

    // Organization
    if let Some(org) = person.organizations.as_ref().and_then(|o| o.first()) {
        if let Some(ref name) = org.name {
            let _ = write!(vcard, "ORG:{name}\r\n");
        }
        if let Some(ref title) = org.title {
            let _ = write!(vcard, "TITLE:{title}\r\n");
        }
    }

    // Phone numbers
    if let Some(ref phones) = person.phone_numbers {
        for phone in phones {
            if let Some(ref value) = phone.value {
                let ptype = phone
                    .type_
                    .as_deref()
                    .or(phone.formatted_type.as_deref())
                    .unwrap_or("voice");
                let vcard_type = google_phone_type_to_vcard(ptype);
                let _ = write!(vcard, "TEL;TYPE={vcard_type}:{value}\r\n");
            }
        }
    }

    // Email addresses
    if let Some(ref emails) = person.email_addresses {
        for email in emails {
            if let Some(ref value) = email.value {
                let etype = email
                    .type_
                    .as_deref()
                    .or(email.formatted_type.as_deref())
                    .unwrap_or("other");
                let vcard_type = google_email_type_to_vcard(etype);
                let _ = write!(vcard, "EMAIL;TYPE={vcard_type}:{value}\r\n");
            }
        }
    }

    // Addresses
    if let Some(ref addresses) = person.addresses {
        for addr in addresses {
            let street = addr.street_address.as_deref().unwrap_or("");
            let city = addr.city.as_deref().unwrap_or("");
            let region = addr.region.as_deref().unwrap_or("");
            let postal = addr.postal_code.as_deref().unwrap_or("");
            let country = addr.country.as_deref().unwrap_or("");
            let atype = addr.type_.as_deref().unwrap_or("other");
            let vcard_type = google_address_type_to_vcard(atype);
            let _ = write!(
                vcard,
                "ADR;TYPE={vcard_type}:;;{street};{city};{region};{postal};{country}\r\n"
            );
        }
    }

    // Birthday
    if let Some(ref birthdays) = person.birthdays
        && let Some(bday) = birthdays.first()
        && let Some(ref date) = bday.date
        && let (Some(y), Some(m), Some(d)) = (date.year, date.month, date.day)
    {
        let _ = write!(vcard, "BDAY:{y:04}-{m:02}-{d:02}\r\n");
    }

    vcard.push_str("END:VCARD\r\n");
    vcard
}
