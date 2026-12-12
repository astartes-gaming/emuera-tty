# android/translation-config Specification

## Purpose

Provides a translation configuration screen in the Android app that lets users choose and configure the inline translation engine (Ollama, LibreTranslate, Bergamot, Argos, translate-shell, DeepL, custom command, or file-based), target language, source language, what to translate, and translation file paths.

## Requirements

### Requirement: Translation engine selection
The translation screen SHALL display the translator choices emuera-tty has and allow choosing one, SHALL keep the choice in the config file, and SHALL say that the translator does not run on Android yet.

#### Scenario: Choose a translator
- **WHEN** user chooses "Ollama" from the translator list
- **THEN** the choice is kept in the config file, and the screen says the translator is not applied on Android yet

#### Scenario: Select Ollama as translator
- **WHEN** user chooses "Ollama" from the translator list
- **THEN** the choice is kept in the config file, and the screen says the translator is not applied on Android yet

#### Scenario: Select translate-shell (online)
- **WHEN** user chooses "translate-shell"
- **THEN** the choice is kept in the config file, and the screen says the translator is not applied on Android yet

#### Scenario: Select DeepL with API key
- **WHEN** user chooses "DeepL"
- **THEN** the choice is kept in the config file, and the screen says the translator is not applied on Android yet

#### Scenario: Select file-based translation only
- **WHEN** user chooses "file" (no translator)
- **THEN** the choice is kept in the config file, and the screen says the translator is not applied on Android yet

#### Scenario: The screen says what is not working
- **WHEN** user opens the translation screen
- **THEN** it says that the choices are kept for later and that the game is not translated on Android yet

### Requirement: Translate to language selection
The translation screen SHALL allow selecting the target language from: English, Spanish, Portuguese, French, German, Italian, Russian, Japanese, Chinese, Korean, and SHALL keep it in the config file.

#### Scenario: Change target language to Spanish
- **WHEN** user sets "Translate to" to "es"
- **THEN** the choice is kept in the config file, and the screen says the game is not translated on Android yet

### Requirement: Translate from language selection
The translation screen SHALL allow selecting the source language detection mode: auto (detect Japanese/English), Japanese only, English only, and SHALL keep it in the config file.

#### Scenario: Set source to Japanese only
- **WHEN** user sets "Translate from" to "ja"
- **THEN** the choice is kept in the config file, and the screen says the game is not translated on Android yet

### Requirement: Translate what selection
The translation screen SHALL allow selecting what text gets translated: auto (dialog unless target is English), dialog only (character speech), or all (menus and labels too, never maps), and SHALL keep it in the config file.

#### Scenario: Translate all text
- **WHEN** user sets "Translate what" to "all"
- **THEN** the choice is kept in the config file, and the screen says the game is not translated on Android yet
