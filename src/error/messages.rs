//! End-user wording for every [`ErrorCode`], one translation per supported
//! [`Language`]. Kept short and non-technical on purpose: it's what the
//! application shows on screen, so it must never carry paths, ids, server
//! messages or anything else the technical error (`Error`'s `Display`)
//! does. Supported languages match the application's own translations
//! (`../application/shared/src/commonMain/composeResources/values*`).

use super::ErrorCode;

/// A language the SDK has error wording for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Language {
    English,
    French,
}

impl Language {
    /// Parses a short code (`"fr"`) or a locale (`"fr-FR"`, `"fr_FR.UTF-8"`),
    /// case-insensitively, falling back to [`Language::English`] for
    /// anything it doesn't recognize.
    pub(crate) fn parse(language: &str) -> Self {
        let code = language
            .split(['-', '_', '.'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();

        match code.as_str() {
            "fr" => Language::French,
            _ => Language::English,
        }
    }
}

pub(super) fn user_message(code: ErrorCode, language: Language) -> &'static str {
    let (en, fr) = match code {
        ErrorCode::Io => (
            "A file on this device couldn't be read or written.",
            "Un fichier de cet appareil n'a pas pu être lu ou écrit.",
        ),
        ErrorCode::Database => (
            "The data stored on this device couldn't be accessed.",
            "Les données enregistrées sur cet appareil sont inaccessibles.",
        ),
        ErrorCode::DatabaseMigration => (
            "The data stored on this device couldn't be updated to this version of the app.",
            "Les données enregistrées sur cet appareil n'ont pas pu être mises à jour pour cette version de l'application.",
        ),
        ErrorCode::DataDirectory => (
            "The app's data folder couldn't be found on this device.",
            "Le dossier de données de l'application est introuvable sur cet appareil.",
        ),
        ErrorCode::Json => (
            "Some data is in an unexpected format.",
            "Certaines données sont dans un format inattendu.",
        ),
        ErrorCode::MessagePackEncode => (
            "Some data couldn't be prepared for saving.",
            "Certaines données n'ont pas pu être préparées pour l'enregistrement.",
        ),
        ErrorCode::MessagePackDecode => (
            "Some saved data couldn't be read back.",
            "Certaines données enregistrées n'ont pas pu être relues.",
        ),
        ErrorCode::InvalidUuid => ("An identifier is invalid.", "Un identifiant est invalide."),
        ErrorCode::InvalidInteger => ("A number is invalid.", "Un nombre est invalide."),
        ErrorCode::TaskFailed => (
            "A background task stopped unexpectedly.",
            "Une tâche en arrière-plan s'est arrêtée de manière inattendue.",
        ),
        ErrorCode::InvalidClientName => (
            "The application is misconfigured: its name is invalid.",
            "L'application est mal configurée : son nom est invalide.",
        ),
        ErrorCode::ClientAlreadyRunning => (
            "Fyde is already running on this device. Close the other window first.",
            "Fyde est déjà ouvert sur cet appareil. Fermez d'abord l'autre fenêtre.",
        ),
        ErrorCode::InvalidModelsDirectory => (
            "The application is misconfigured: its models folder is inside its data folder.",
            "L'application est mal configurée : son dossier de modèles est dans son dossier de données.",
        ),
        ErrorCode::Encryption => (
            "Your data couldn't be encrypted or decrypted.",
            "Vos données n'ont pas pu être chiffrées ou déchiffrées.",
        ),
        ErrorCode::CredentialStore => (
            "This device's secure storage couldn't be accessed.",
            "Le stockage sécurisé de cet appareil est inaccessible.",
        ),
        ErrorCode::SecureStorageUnavailable => (
            "This device has no secure storage for your account's keys.",
            "Cet appareil ne dispose d'aucun stockage sécurisé pour les clés de votre compte.",
        ),
        ErrorCode::ModelDownloadFailed => (
            "The files document analysis needs couldn't be downloaded. Check your connection and try again.",
            "Les fichiers nécessaires à l'analyse des documents n'ont pas pu être téléchargés. Vérifiez votre connexion et réessayez.",
        ),
        ErrorCode::ModelCorrupted => (
            "A file document analysis needs arrived damaged and was discarded. Try again.",
            "Un fichier nécessaire à l'analyse des documents est arrivé endommagé et a été supprimé. Réessayez.",
        ),
        ErrorCode::ModelLoadFailed => (
            "Document analysis isn't available on this device.",
            "L'analyse des documents n'est pas disponible sur cet appareil.",
        ),
        ErrorCode::ModelUnavailable => (
            "The files document analysis needs can no longer be downloaded. Update the application.",
            "Les fichiers nécessaires à l'analyse des documents ne peuvent plus être téléchargés. Mettez l'application à jour.",
        ),
        ErrorCode::McpServerPortUnavailable => (
            "The local MCP server couldn't start: another application is already using its port. Choose another port.",
            "Le serveur MCP local n'a pas pu démarrer : une autre application utilise déjà son port. Choisissez-en un autre.",
        ),
        ErrorCode::InvalidMcpToolArguments => (
            "An assistant connected to the local MCP server sent a request that can't be carried out.",
            "Un assistant connecté au serveur MCP local a envoyé une requête impossible à exécuter.",
        ),
        ErrorCode::InvalidServerUrl => (
            "The server address is invalid.",
            "L'adresse du serveur est invalide.",
        ),
        ErrorCode::ServerUnreachable => (
            "Couldn't connect to the server. Check your internet connection.",
            "Impossible de se connecter au serveur. Vérifiez votre connexion internet.",
        ),
        ErrorCode::InvalidServerResponse => (
            "The server sent an unexpected response.",
            "Le serveur a envoyé une réponse inattendue.",
        ),
        ErrorCode::ServerUnavailable => (
            "The server is temporarily unavailable. Please try again later.",
            "Le serveur est temporairement indisponible. Veuillez réessayer plus tard.",
        ),
        ErrorCode::ServerTimeout => (
            "The server took too long to respond.",
            "Le serveur a mis trop de temps à répondre.",
        ),
        ErrorCode::RequestCancelled => ("The request was cancelled.", "La requête a été annulée."),
        ErrorCode::Unauthenticated => (
            "You need to be logged in to do this.",
            "Vous devez être connecté pour effectuer cette action.",
        ),
        ErrorCode::PermissionDenied => (
            "You're not allowed to do this.",
            "Vous n'êtes pas autorisé à effectuer cette action.",
        ),
        ErrorCode::NotFoundOnServer => (
            "This item no longer exists on the server.",
            "Cet élément n'existe plus sur le serveur.",
        ),
        ErrorCode::AlreadyExists => (
            "This already exists. If it's a username, please choose another one.",
            "Cet élément existe déjà. S'il s'agit d'un nom d'utilisateur, veuillez en choisir un autre.",
        ),
        ErrorCode::InvalidRequest => (
            "The server rejected the request as invalid.",
            "Le serveur a rejeté la requête comme invalide.",
        ),
        ErrorCode::FailedPrecondition => (
            "This can't be done right now. Please try again.",
            "Cette action est impossible pour le moment. Veuillez réessayer.",
        ),
        ErrorCode::QuotaExceeded => (
            "Your plan's limit is reached.",
            "La limite de votre offre est atteinte.",
        ),
        ErrorCode::NotSupportedByServer => (
            "The server doesn't support this feature yet.",
            "Le serveur ne prend pas encore en charge cette fonctionnalité.",
        ),
        ErrorCode::ServerError => (
            "Something went wrong on the server. Please try again later.",
            "Une erreur est survenue sur le serveur. Veuillez réessayer plus tard.",
        ),
        ErrorCode::InvalidCredentials => (
            "Wrong username or password.",
            "Nom d'utilisateur ou mot de passe incorrect.",
        ),
        ErrorCode::AlreadyLoggedIn => (
            "You're already logged in on this device. Log out first.",
            "Vous êtes déjà connecté sur cet appareil. Déconnectez-vous d'abord.",
        ),
        ErrorCode::SessionExpired => (
            "Your session has expired. Please log in again.",
            "Votre session a expiré. Veuillez vous reconnecter.",
        ),
        ErrorCode::WeakPassword => (
            "This password is too easy to guess. Make it longer, or mix letters, digits and symbols.",
            "Ce mot de passe est trop facile à deviner. Allongez-le, ou mélangez lettres, chiffres et symboles.",
        ),
        ErrorCode::InvalidRecoveryKey => (
            "This recovery key is incorrect. Check every word, in order, or use your account's latest recovery key.",
            "Cette clé de récupération est incorrecte. Vérifiez chaque mot, dans l'ordre, ou utilisez la dernière clé de récupération de votre compte.",
        ),
        ErrorCode::UsernameUnknown => (
            "This device doesn't know your username yet. Log out and sign in again to change your password.",
            "Cet appareil ne connaît pas encore votre nom d'utilisateur. Déconnectez-vous puis reconnectez-vous pour changer votre mot de passe.",
        ),
        ErrorCode::NotSignedIn => ("Sign in first.", "Connectez-vous d'abord."),
        ErrorCode::AccountDeletionRefused => (
            "An administrator account can't be deleted from the app. Ask another administrator.",
            "Un compte administrateur ne peut pas être supprimé depuis l'application. Demandez à un autre administrateur.",
        ),
        ErrorCode::UnsupportedDocumentExtension => (
            "This file type isn't supported. Only PDF files can be added.",
            "Ce type de fichier n'est pas pris en charge. Seuls les fichiers PDF peuvent être ajoutés.",
        ),
        ErrorCode::UnreadablePdf => (
            "This PDF file couldn't be read.",
            "Ce fichier PDF n'a pas pu être lu.",
        ),
        ErrorCode::InvalidChangelogEvent => (
            "A change received from the server couldn't be applied.",
            "Une modification reçue du serveur n'a pas pu être appliquée.",
        ),
        ErrorCode::InvalidDocumentType => (
            "The document's type is not recognized.",
            "Le type du document n'est pas reconnu.",
        ),
        ErrorCode::InvalidAttribute => (
            "One of the document's attributes is not valid.",
            "L'un des attributs du document n'est pas valide.",
        ),
        ErrorCode::DocumentTooLarge => (
            "This document is too large to be saved.",
            "Ce document est trop volumineux pour être enregistré.",
        ),
        ErrorCode::InvalidFolderName => (
            "A folder name must be 1 to 60 characters long.",
            "Le nom d'un dossier doit faire de 1 à 60 caractères.",
        ),
        ErrorCode::FolderNameTaken => (
            "A folder with this name already exists here.",
            "Un dossier porte déjà ce nom ici.",
        ),
        ErrorCode::DocumentNotFound => (
            "This document couldn't be found.",
            "Ce document est introuvable.",
        ),
        ErrorCode::AttributeNotFound => (
            "This attribute couldn't be found.",
            "Cet attribut est introuvable.",
        ),
        ErrorCode::DefaultAttribute => (
            "This is a default attribute: it can't be redefined or removed.",
            "C'est un attribut par défaut : il ne peut être ni redéfini ni supprimé.",
        ),
        ErrorCode::TooManyCustomAttributes => (
            "You can't create more than 100 attributes of your own.",
            "Vous ne pouvez pas créer plus de 100 attributs personnalisés.",
        ),
        ErrorCode::InvalidBinRetention => (
            "Documents can stay in the bin from 1 to 365 days.",
            "Les documents peuvent rester dans la corbeille de 1 à 365 jours.",
        ),
        ErrorCode::FolderNotFound => (
            "This folder couldn't be found.",
            "Ce dossier est introuvable.",
        ),
        ErrorCode::InvalidFolderMove => (
            "A folder can't be moved into itself or one of its subfolders.",
            "Un dossier ne peut pas être déplacé dans lui-même ni dans l'un de ses sous-dossiers.",
        ),
        ErrorCode::InvalidFolderAppearance => (
            "Only a top-level folder has its own colour and icon.",
            "Seul un dossier principal a sa propre couleur et sa propre icône.",
        ),
        ErrorCode::InvalidSearchQuery => (
            "This search isn't valid.",
            "Cette recherche n'est pas valide.",
        ),
        ErrorCode::DuplicateDocument => (
            "This document has already been added.",
            "Ce document a déjà été ajouté.",
        ),
        ErrorCode::ScriptNotFound => (
            "This add-on couldn't be found.",
            "Cette extension est introuvable.",
        ),
        ErrorCode::MissingScriptParameter => (
            "This add-on is missing a required setting.",
            "Il manque un paramètre obligatoire à cette extension.",
        ),
        ErrorCode::InvalidScriptParameterChoice => (
            "One of this add-on's settings has a value it doesn't offer.",
            "Un paramètre de cette extension a une valeur qu'elle ne propose pas.",
        ),
        ErrorCode::InvalidScriptType => (
            "This add-on's type is not recognized.",
            "Le type de cette extension n'est pas reconnu.",
        ),
        ErrorCode::ScriptFailed => (
            "The add-on failed while running.",
            "L'extension a échoué pendant son exécution.",
        ),
        ErrorCode::BrowserFailed => (
            "The add-on's built-in browser ran into a problem.",
            "Le navigateur intégré de l'extension a rencontré un problème.",
        ),
        ErrorCode::ScriptNotInstalled => (
            "This account isn't set up on this device yet.",
            "Ce compte n'est pas encore configuré sur cet appareil.",
        ),
        ErrorCode::InvalidSourcesFile => (
            "This isn't a Fyde sources file, or it's damaged.",
            "Ce n'est pas un fichier de sources Fyde, ou il est abîmé.",
        ),
        ErrorCode::SourcesFileWrongPassword => (
            "This password doesn't open this file. Check it, or ask whoever exported it.",
            "Ce mot de passe n'ouvre pas ce fichier. Vérifiez-le, ou demandez-le à qui l'a exporté.",
        ),
        ErrorCode::SourcesFileTooNew => (
            "This file was made by a newer version of Fyde: update the app to open it.",
            "Ce fichier vient d'une version plus récente de Fyde : mettez l'application à jour pour l'ouvrir.",
        ),
        ErrorCode::InvalidInstallationLabel => (
            "An account name must be at most 60 characters long.",
            "Le nom d'un compte doit faire au plus 60 caractères.",
        ),
        ErrorCode::ScraperCredentialsRejected => (
            "The site refused the username or password.",
            "Le site a refusé l'identifiant ou le mot de passe.",
        ),
        ErrorCode::ScraperVerificationFailed => (
            "The verification code was refused, expired or not entered.",
            "Le code de vérification a été refusé, a expiré ou n'a pas été saisi.",
        ),
        ErrorCode::ScriptLimitExceeded => (
            "The add-on used more memory or time than it's allowed.",
            "L'extension a utilisé plus de mémoire ou de temps qu'elle n'y est autorisée.",
        ),
        ErrorCode::ScraperSiteUnreachable => (
            "The site couldn't be reached. Please try again later.",
            "Le site est injoignable. Veuillez réessayer plus tard.",
        ),
        ErrorCode::ScraperRunStopped => (
            "The add-on was stopped before it finished.",
            "L'extension a été arrêtée avant la fin.",
        ),
    };

    match language {
        Language::English => en,
        Language::French => fr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_short_codes_and_locales() {
        assert_eq!(Language::parse("fr"), Language::French);
        assert_eq!(Language::parse("FR"), Language::French);
        assert_eq!(Language::parse("fr-CA"), Language::French);
        assert_eq!(Language::parse("fr_FR.UTF-8"), Language::French);
        assert_eq!(Language::parse("en"), Language::English);
    }

    #[test]
    fn parse_falls_back_to_english() {
        assert_eq!(Language::parse("de"), Language::English);
        assert_eq!(Language::parse("C"), Language::English);
        assert_eq!(Language::parse(""), Language::English);
    }
}
