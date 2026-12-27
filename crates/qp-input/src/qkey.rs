//! Canonical key name, Linux evdev, and X11/GDK keyval translation to QEMU `qnum`
//! (AT Set 1 scancodes with `0x80` set for `0xE0`-extended keys), matching
//! `/usr/share/qemu/keymaps/en-us` and `org.qemu.Display1.Keyboard.Press/Release`.

use std::borrow::Cow;

/// Maps a canonical key name (or common alias such as `"W"`, `"LeftShift"`, `"KEY_SPACE"`)
/// to its QEMU `qnum` keyboard code.
pub fn canonical_name_to_qnum(raw: &str) -> Option<u32> {
    let key = raw.trim();
    if key.is_empty() {
        return None;
    }

    // Handle single ASCII or Cyrillic characters directly (mapped to physical US-QWERTY qnum).
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if let Some(qnum) = match ch {
            'ё' | 'Ё' | 'ґ' | 'Ґ' => Some(0x29),
            'й' | 'Й' => Some(0x10),
            'ц' | 'Ц' => Some(0x11),
            'у' | 'У' => Some(0x12),
            'к' | 'К' => Some(0x13),
            'е' | 'Е' => Some(0x14),
            'н' | 'Н' => Some(0x15),
            'г' | 'Г' => Some(0x16),
            'ш' | 'Ш' => Some(0x17),
            'щ' | 'Щ' => Some(0x18),
            'з' | 'З' => Some(0x19),
            'х' | 'Х' => Some(0x1a),
            'ъ' | 'Ъ' | 'ї' | 'Ї' => Some(0x1b),
            'ф' | 'Ф' => Some(0x1e),
            'ы' | 'Ы' | 'і' | 'І' => Some(0x1f),
            'в' | 'В' => Some(0x20),
            'а' | 'А' => Some(0x21),
            'п' | 'П' => Some(0x22),
            'р' | 'Р' => Some(0x23),
            'о' | 'О' => Some(0x24),
            'л' | 'Л' => Some(0x25),
            'д' | 'Д' => Some(0x26),
            'ж' | 'Ж' => Some(0x27),
            'э' | 'Э' | 'є' | 'Є' => Some(0x28),
            'я' | 'Я' => Some(0x2c),
            'ч' | 'Ч' => Some(0x2d),
            'с' | 'С' => Some(0x2e),
            'м' | 'М' => Some(0x2f),
            'и' | 'И' => Some(0x30),
            'т' | 'Т' => Some(0x31),
            'ь' | 'Ь' => Some(0x32),
            'б' | 'Б' => Some(0x33),
            'ю' | 'Ю' => Some(0x34),
            _ => None,
        } {
            return Some(qnum);
        }
    }

    // Handle single ASCII punctuation or alphanumeric tokens directly.
    if key.len() == 1 {
        let ch = key.as_bytes()[0].to_ascii_lowercase();
        return match ch {
            b'a' => Some(0x1e),
            b'b' => Some(0x30),
            b'c' => Some(0x2e),
            b'd' => Some(0x20),
            b'e' => Some(0x12),
            b'f' => Some(0x21),
            b'g' => Some(0x22),
            b'h' => Some(0x23),
            b'i' => Some(0x17),
            b'j' => Some(0x24),
            b'k' => Some(0x25),
            b'l' => Some(0x26),
            b'm' => Some(0x32),
            b'n' => Some(0x31),
            b'o' => Some(0x18),
            b'p' => Some(0x19),
            b'q' => Some(0x10),
            b'r' => Some(0x13),
            b's' => Some(0x1f),
            b't' => Some(0x14),
            b'u' => Some(0x16),
            b'v' => Some(0x2f),
            b'w' => Some(0x11),
            b'x' => Some(0x2d),
            b'y' => Some(0x15),
            b'z' => Some(0x2c),
            b'1' => Some(0x02),
            b'2' => Some(0x03),
            b'3' => Some(0x04),
            b'4' => Some(0x05),
            b'5' => Some(0x06),
            b'6' => Some(0x07),
            b'7' => Some(0x08),
            b'8' => Some(0x09),
            b'9' => Some(0x0a),
            b'0' => Some(0x0b),
            b'-' => Some(0x0c),
            b'=' => Some(0x0d),
            b'[' => Some(0x1a),
            b']' => Some(0x1b),
            b';' => Some(0x27),
            b'\'' => Some(0x28),
            b'`' | b'~' => Some(0x29),
            b'\\' => Some(0x2b),
            b',' => Some(0x33),
            b'.' => Some(0x34),
            b'/' => Some(0x35),
            b'+' => Some(0x4e),
            b'*' => Some(0x37),
            _ => None,
        };
    }

    let mut stack_buf = [0u8; 64];
    let owned_norm;
    let norm_str = if let Some(s) = normalize_key_lookup_buf(key, &mut stack_buf) {
        s
    } else {
        owned_norm = normalize_key_lookup(key);
        owned_norm.as_str()
    };
    match norm_str {
        // Letters (DOM `KeyA`..`KeyZ` and `KEY_A`..`KEY_Z`)
        "keya" => Some(0x1e),
        "keyb" => Some(0x30),
        "keyc" => Some(0x2e),
        "keyd" => Some(0x20),
        "keye" => Some(0x12),
        "keyf" => Some(0x21),
        "keyg" => Some(0x22),
        "keyh" => Some(0x23),
        "keyi" => Some(0x17),
        "keyj" => Some(0x24),
        "keyk" => Some(0x25),
        "keyl" => Some(0x26),
        "keym" => Some(0x32),
        "keyn" => Some(0x31),
        "keyo" => Some(0x18),
        "keyp" => Some(0x19),
        "keyq" => Some(0x10),
        "keyr" => Some(0x13),
        "keys" => Some(0x1f),
        "keyt" => Some(0x14),
        "keyu" => Some(0x16),
        "keyv" => Some(0x2f),
        "keyw" => Some(0x11),
        "keyx" => Some(0x2d),
        "keyy" => Some(0x15),
        "keyz" => Some(0x2c),

        // Digits (`Digit0`..`Digit9` and `KEY_0`..`KEY_9`)
        "digit1" | "key1" => Some(0x02),
        "digit2" | "key2" => Some(0x03),
        "digit3" | "key3" => Some(0x04),
        "digit4" | "key4" => Some(0x05),
        "digit5" | "key5" => Some(0x06),
        "digit6" | "key6" => Some(0x07),
        "digit7" | "key7" => Some(0x08),
        "digit8" | "key8" => Some(0x09),
        "digit9" | "key9" => Some(0x0a),
        "digit0" | "key0" => Some(0x0b),

        // Function keys
        "f1" => Some(0x3b),
        "f2" => Some(0x3c),
        "f3" => Some(0x3d),
        "f4" => Some(0x3e),
        "f5" => Some(0x3f),
        "f6" => Some(0x40),
        "f7" => Some(0x41),
        "f8" => Some(0x42),
        "f9" => Some(0x43),
        "f10" => Some(0x44),
        "f11" => Some(0x57),
        "f12" => Some(0x58),
        "f13" => Some(0x5d),
        "f14" => Some(0x5e),
        "f15" => Some(0x5f),
        "f16" => Some(0x55),
        "f17" => Some(0x83),
        "f18" => Some(0xf7),
        "f19" => Some(0x84),
        "f20" => Some(0x5a),
        "f21" => Some(0x74),
        "f22" => Some(0xf9),
        "f23" => Some(0x6d),
        "f24" => Some(0x6f),

        // Primary controls
        "escape" | "esc" => Some(0x01),
        "backspace" | "bksp" => Some(0x0e),
        "tab" => Some(0x0f),
        "enter" | "return" | "ret" => Some(0x1c),
        "space" | "spacebar" | "spc" => Some(0x39),

        // Modifiers and locks
        "controlleft" | "leftctrl" | "ctrl" | "control" | "lctrl" => Some(0x1d),
        "controlright" | "rightctrl" | "ctrlr" | "rctrl" => Some(0x9d),
        "shiftleft" | "leftshift" | "shift" | "lshift" => Some(0x2a),
        "shiftright" | "rightshift" | "shiftr" | "rshift" => Some(0x36),
        "altleft" | "leftalt" | "alt" | "lalt" => Some(0x38),
        "altright" | "rightalt" | "altr" | "ralt" | "altgr" => Some(0xb8),
        "metaleft" | "leftmeta" | "superleft" | "leftsuper" | "metal" | "superl" | "super"
        | "meta" | "winleft" => Some(0xdb),
        "metaright" | "rightmeta" | "superright" | "rightsuper" | "metar" | "superr"
        | "winright" => Some(0xdc),
        "capslock" | "capital" => Some(0x3a),
        "numlock" => Some(0x45),
        "scrolllock" => Some(0x46),

        // Punctuation
        "minus" => Some(0x0c),
        "equal" | "equals" => Some(0x0d),
        "bracketleft" | "leftbracket" => Some(0x1a),
        "bracketright" | "rightbracket" => Some(0x1b),
        "semicolon" => Some(0x27),
        "quote" | "apostrophe" => Some(0x28),
        "backquote" | "grave" | "graveaccent" | "tilde" => Some(0x29),
        "backslash" => Some(0x2b),
        "comma" => Some(0x33),
        "period" | "dot" => Some(0x34),
        "slash" => Some(0x35),
        "intlbackslash" | "less" => Some(0x56),

        // Navigation & editing
        "arrowup" | "up" => Some(0xc8),
        "arrowdown" | "down" => Some(0xd0),
        "arrowleft" | "left" => Some(0xcb),
        "arrowright" | "right" => Some(0xcd),
        "home" => Some(0xc7),
        "end" => Some(0xcf),
        "pageup" | "pgup" | "prior" => Some(0xc9),
        "pagedown" | "pgdn" | "next" => Some(0xd1),
        "insert" | "ins" => Some(0xd2),
        "delete" | "del" => Some(0xd3),
        "printscreen" | "print" | "sysrq" => Some(0x54),
        "pause" | "break" => Some(0xc6),
        "contextmenu" | "compose" => Some(0xdd),
        "menu" => Some(0x9e),

        // Numpad
        "numpad0" | "kp0" => Some(0x52),
        "numpad1" | "kp1" => Some(0x4f),
        "numpad2" | "kp2" => Some(0x50),
        "numpad3" | "kp3" => Some(0x51),
        "numpad4" | "kp4" => Some(0x4b),
        "numpad5" | "kp5" => Some(0x4c),
        "numpad6" | "kp6" => Some(0x4d),
        "numpad7" | "kp7" => Some(0x47),
        "numpad8" | "kp8" => Some(0x48),
        "numpad9" | "kp9" => Some(0x49),
        "numpaddecimal" | "kpdecimal" | "kpdot" => Some(0x53),
        "numpadmultiply" | "kpmultiply" => Some(0x37),
        "numpadsubtract" | "kpsubtract" => Some(0x4a),
        "numpadadd" | "kpadd" => Some(0x4e),
        "numpadenter" | "kpenter" => Some(0x9c),
        "numpaddivide" | "kpdivide" | "kpslash" => Some(0xb5),
        "numpadequal" | "kpequals" | "kpequal" => Some(0x59),
        "numpadcomma" | "kpcomma" => Some(0x7e),

        // Android / AC / media keys
        "acback" | "browserback" | "androidback" => Some(0xea),
        "acforward" | "browserforward" => Some(0xe9),
        "achome" | "browserhome" | "androidhome" => Some(0xb2),
        "androidrecent" | "androidrecents" | "appswitch" | "recentapps" => Some(0x8b),
        "acrefresh" | "browserrefresh" => Some(0xe7),
        "audiomute" | "volumemute" => Some(0xa0),
        "volumedown" | "audiovolumedown" => Some(0xae),
        "volumeup" | "audiovolumeup" => Some(0xb0),
        "audioplay" | "mediaplaypause" | "mediaplay" => Some(0xa2),
        "audiostop" | "mediastop" => Some(0xa4),
        "audioprev" | "mediatrackprevious" | "mediaprev" => Some(0x90),
        "audionext" | "mediatracknext" | "medianext" => Some(0x99),

        // Legacy X11 Cyrillic keysym names mapped to physical US-QWERTY positions
        "cyrillicio" | "ukrainianghewithupturn" => Some(0x29),
        "cyrillicshorti" => Some(0x10),
        "cyrillictse" => Some(0x11),
        "cyrillicu" => Some(0x12),
        "cyrillicka" => Some(0x13),
        "cyrillicie" => Some(0x14),
        "cyrillicen" => Some(0x15),
        "cyrillicghe" => Some(0x16),
        "cyrillicsha" => Some(0x17),
        "cyrillicshcha" => Some(0x18),
        "cyrillicze" => Some(0x19),
        "cyrillicha" => Some(0x1a),
        "cyrillichardsign" | "ukrainianyi" => Some(0x1b),
        "cyrillicef" => Some(0x1e),
        "cyrillicyeru" | "ukrainiani" => Some(0x1f),
        "cyrillicve" => Some(0x20),
        "cyrillica" => Some(0x21),
        "cyrillicpe" => Some(0x22),
        "cyrillicer" => Some(0x23),
        "cyrillico" => Some(0x24),
        "cyrillicel" => Some(0x25),
        "cyrillicde" => Some(0x26),
        "cyrilliczhe" => Some(0x27),
        "cyrillice" | "ukrainianie" => Some(0x28),
        "cyrillicya" => Some(0x2c),
        "cyrillicche" => Some(0x2d),
        "cyrillices" => Some(0x2e),
        "cyrillicem" => Some(0x2f),
        "cyrillici" => Some(0x30),
        "cyrillicte" => Some(0x31),
        "cyrillicsoftsign" => Some(0x32),
        "cyrillicbe" => Some(0x33),
        "cyrillicyu" => Some(0x34),
        _ => None,
    }
}

/// Maps a Linux `evdev` key code (`linux/input-event-codes.h`) to QEMU `qnum`.
pub fn evdev_to_qnum(evdev: u32) -> Option<u32> {
    match evdev {
        1 => Some(0x01),   // KEY_ESC
        2 => Some(0x02),   // KEY_1
        3 => Some(0x03),   // KEY_2
        4 => Some(0x04),   // KEY_3
        5 => Some(0x05),   // KEY_4
        6 => Some(0x06),   // KEY_5
        7 => Some(0x07),   // KEY_6
        8 => Some(0x08),   // KEY_7
        9 => Some(0x09),   // KEY_8
        10 => Some(0x0a),  // KEY_9
        11 => Some(0x0b),  // KEY_0
        12 => Some(0x0c),  // KEY_MINUS
        13 => Some(0x0d),  // KEY_EQUAL
        14 => Some(0x0e),  // KEY_BACKSPACE
        15 => Some(0x0f),  // KEY_TAB
        16 => Some(0x10),  // KEY_Q
        17 => Some(0x11),  // KEY_W
        18 => Some(0x12),  // KEY_E
        19 => Some(0x13),  // KEY_R
        20 => Some(0x14),  // KEY_T
        21 => Some(0x15),  // KEY_Y
        22 => Some(0x16),  // KEY_U
        23 => Some(0x17),  // KEY_I
        24 => Some(0x18),  // KEY_O
        25 => Some(0x19),  // KEY_P
        26 => Some(0x1a),  // KEY_LEFTBRACE
        27 => Some(0x1b),  // KEY_RIGHTBRACE
        28 => Some(0x1c),  // KEY_ENTER
        29 => Some(0x1d),  // KEY_LEFTCTRL
        30 => Some(0x1e),  // KEY_A
        31 => Some(0x1f),  // KEY_S
        32 => Some(0x20),  // KEY_D
        33 => Some(0x21),  // KEY_F
        34 => Some(0x22),  // KEY_G
        35 => Some(0x23),  // KEY_H
        36 => Some(0x24),  // KEY_J
        37 => Some(0x25),  // KEY_K
        38 => Some(0x26),  // KEY_L
        39 => Some(0x27),  // KEY_SEMICOLON
        40 => Some(0x28),  // KEY_APOSTROPHE
        41 => Some(0x29),  // KEY_GRAVE
        42 => Some(0x2a),  // KEY_LEFTSHIFT
        43 => Some(0x2b),  // KEY_BACKSLASH
        44 => Some(0x2c),  // KEY_Z
        45 => Some(0x2d),  // KEY_X
        46 => Some(0x2e),  // KEY_C
        47 => Some(0x2f),  // KEY_V
        48 => Some(0x30),  // KEY_B
        49 => Some(0x31),  // KEY_N
        50 => Some(0x32),  // KEY_M
        51 => Some(0x33),  // KEY_COMMA
        52 => Some(0x34),  // KEY_DOT
        53 => Some(0x35),  // KEY_SLASH
        54 => Some(0x36),  // KEY_RIGHTSHIFT
        55 => Some(0x37),  // KEY_KPASTERISK
        56 => Some(0x38),  // KEY_LEFTALT
        57 => Some(0x39),  // KEY_SPACE
        58 => Some(0x3a),  // KEY_CAPSLOCK
        59 => Some(0x3b),  // KEY_F1
        60 => Some(0x3c),  // KEY_F2
        61 => Some(0x3d),  // KEY_F3
        62 => Some(0x3e),  // KEY_F4
        63 => Some(0x3f),  // KEY_F5
        64 => Some(0x40),  // KEY_F6
        65 => Some(0x41),  // KEY_F7
        66 => Some(0x42),  // KEY_F8
        67 => Some(0x43),  // KEY_F9
        68 => Some(0x44),  // KEY_F10
        69 => Some(0x45),  // KEY_NUMLOCK
        70 => Some(0x46),  // KEY_SCROLLLOCK
        71 => Some(0x47),  // KEY_KP7
        72 => Some(0x48),  // KEY_KP8
        73 => Some(0x49),  // KEY_KP9
        74 => Some(0x4a),  // KEY_KPMINUS
        75 => Some(0x4b),  // KEY_KP4
        76 => Some(0x4c),  // KEY_KP5
        77 => Some(0x4d),  // KEY_KP6
        78 => Some(0x4e),  // KEY_KPPLUS
        79 => Some(0x4f),  // KEY_KP1
        80 => Some(0x50),  // KEY_KP2
        81 => Some(0x51),  // KEY_KP3
        82 => Some(0x52),  // KEY_KP0
        83 => Some(0x53),  // KEY_KPDOT
        86 => Some(0x56),  // KEY_102ND
        87 => Some(0x57),  // KEY_F11
        88 => Some(0x58),  // KEY_F12
        89 => Some(0x73),  // KEY_RO
        91 => Some(0x77),  // KEY_HIRAGANA
        92 => Some(0x79),  // KEY_HENKAN
        93 => Some(0x70),  // KEY_KATAKANAHIRAGANA
        94 => Some(0x7b),  // KEY_MUHENKAN
        96 => Some(0x9c),  // KEY_KPENTER
        97 => Some(0x9d),  // KEY_RIGHTCTRL
        98 => Some(0xb5),  // KEY_KPSLASH
        99 => Some(0x54),  // KEY_SYSRQ
        100 => Some(0xb8), // KEY_RIGHTALT
        101 => Some(0x5b), // KEY_LINEFEED
        102 => Some(0xc7), // KEY_HOME
        103 => Some(0xc8), // KEY_UP
        104 => Some(0xc9), // KEY_PAGEUP
        105 => Some(0xcb), // KEY_LEFT
        106 => Some(0xcd), // KEY_RIGHT
        107 => Some(0xcf), // KEY_END
        108 => Some(0xd0), // KEY_DOWN
        109 => Some(0xd1), // KEY_PAGEDOWN
        110 => Some(0xd2), // KEY_INSERT
        111 => Some(0xd3), // KEY_DELETE
        113 => Some(0xa0), // KEY_MUTE
        114 => Some(0xae), // KEY_VOLUMEDOWN
        115 => Some(0xb0), // KEY_VOLUMEUP
        116 => Some(0xde), // KEY_POWER
        117 => Some(0x59), // KEY_KPEQUAL
        119 => Some(0xc6), // KEY_PAUSE
        121 => Some(0x7e), // KEY_KPCOMMA
        122 => Some(0x72), // KEY_HANGEUL
        123 => Some(0x71), // KEY_HANJA
        124 => Some(0x7d), // KEY_YEN
        125 => Some(0xdb), // KEY_LEFTMETA
        126 => Some(0xdc), // KEY_RIGHTMETA
        127 => Some(0xdd), // KEY_COMPOSE
        128 => Some(0xe8), // KEY_STOP
        129 => Some(0x85), // KEY_AGAIN
        130 => Some(0x86), // KEY_PROPS
        131 => Some(0x87), // KEY_UNDO
        132 => Some(0x8c), // KEY_FRONT
        133 => Some(0xf8), // KEY_COPY
        134 => Some(0x64), // KEY_OPEN
        135 => Some(0x65), // KEY_PASTE
        136 => Some(0xc1), // KEY_FIND
        137 => Some(0xbc), // KEY_CUT
        138 => Some(0xf5), // KEY_HELP
        139 => Some(0x9e), // KEY_MENU
        140 => Some(0xa1), // KEY_CALC
        142 => Some(0xdf), // KEY_SLEEP
        143 => Some(0xe3), // KEY_WAKEUP
        155 => Some(0xec), // KEY_MAIL
        156 => Some(0xe6), // KEY_BOOKMARKS
        157 => Some(0xeb), // KEY_COMPUTER
        158 => Some(0xea), // KEY_BACK
        159 => Some(0xe9), // KEY_FORWARD
        163 => Some(0x99), // KEY_NEXTSONG
        164 => Some(0xa2), // KEY_PLAYPAUSE
        165 => Some(0x90), // KEY_PREVIOUSSONG
        166 => Some(0xa4), // KEY_STOPCD
        172 => Some(0xb2), // KEY_HOMEPAGE
        173 => Some(0xe7), // KEY_REFRESH
        183 => Some(0x5d), // KEY_F13
        184 => Some(0x5e), // KEY_F14
        185 => Some(0x5f), // KEY_F15
        186 => Some(0x55), // KEY_F16
        187 => Some(0x83), // KEY_F17
        188 => Some(0xf7), // KEY_F18
        189 => Some(0x84), // KEY_F19
        190 => Some(0x5a), // KEY_F20
        191 => Some(0x74), // KEY_F21
        192 => Some(0xf9), // KEY_F22
        193 => Some(0x6d), // KEY_F23
        194 => Some(0x6f), // KEY_F24
        226 => Some(0xed), // KEY_MEDIA
        _ => None,
    }
}

/// Maps an X11/GDK keyval to its canonical QemuPlay key token.
pub fn gdk_keyval_to_canonical(keyval: u32) -> Option<&'static str> {
    match keyval {
        // ASCII letters (case-insensitive mapping to physical key token)
        0x41..=0x5a | 0x61..=0x7a => {
            static LETTERS: [&str; 26] = [
                "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P",
                "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z",
            ];
            let idx = (keyval as u8).to_ascii_lowercase().wrapping_sub(b'a') as usize;
            Some(LETTERS[idx])
        }
        0x30 => Some("Digit0"),
        0x31 => Some("Digit1"),
        0x32 => Some("Digit2"),
        0x33 => Some("Digit3"),
        0x34 => Some("Digit4"),
        0x35 => Some("Digit5"),
        0x36 => Some("Digit6"),
        0x37 => Some("Digit7"),
        0x38 => Some("Digit8"),
        0x39 => Some("Digit9"),
        0x20 => Some("Space"),
        0x27 | 0x22 => Some("Quote"),
        0x2c | 0x3c => Some("Comma"),
        0x2d | 0x5f => Some("Minus"),
        0x2e | 0x3e => Some("Period"),
        0x2f | 0x3f => Some("Slash"),
        0x3b | 0x3a => Some("Semicolon"),
        0x3d | 0x2b => Some("Equal"),
        0x5b | 0x7b => Some("BracketLeft"),
        0x5c | 0x7c => Some("Backslash"),
        0x5d | 0x7d => Some("BracketRight"),
        0x60 | 0x7e => Some("Backquote"),

        // Function keys
        0xffbe => Some("F1"),
        0xffbf => Some("F2"),
        0xffc0 => Some("F3"),
        0xffc1 => Some("F4"),
        0xffc2 => Some("F5"),
        0xffc3 => Some("F6"),
        0xffc4 => Some("F7"),
        0xffc5 => Some("F8"),
        0xffc6 => Some("F9"),
        0xffc7 => Some("F10"),
        0xffc8 => Some("F11"),
        0xffc9 => Some("F12"),

        // Editing / navigation
        0xff08 => Some("Backspace"),
        0xff09 | 0xfe20 => Some("Tab"),
        0xff0d => Some("Enter"),
        0xff13 => Some("Pause"),
        0xff14 => Some("ScrollLock"),
        0xff1b => Some("Escape"),
        0xff50 => Some("Home"),
        0xff51 => Some("ArrowLeft"),
        0xff52 => Some("ArrowUp"),
        0xff53 => Some("ArrowRight"),
        0xff54 => Some("ArrowDown"),
        0xff55 => Some("PageUp"),
        0xff56 => Some("PageDown"),
        0xff57 => Some("End"),
        0xff61 => Some("PrintScreen"),
        0xff63 => Some("Insert"),
        0xff67 => Some("Menu"),
        0xff7f => Some("NumLock"),
        0xffff => Some("Delete"),

        // Modifiers
        0xffe1 => Some("ShiftLeft"),
        0xffe2 => Some("ShiftRight"),
        0xffe3 => Some("ControlLeft"),
        0xffe4 => Some("ControlRight"),
        0xffe5 => Some("CapsLock"),
        0xffe9 => Some("AltLeft"),
        0xffea => Some("AltRight"),
        0xffeb => Some("MetaLeft"),
        0xffec => Some("MetaRight"),
        0xfe03 => Some("AltRight"),

        // Keypad
        0xff8d => Some("NumpadEnter"),
        0xffaa => Some("NumpadMultiply"),
        0xffab => Some("NumpadAdd"),
        0xffac => Some("NumpadComma"),
        0xffad => Some("NumpadSubtract"),
        0xffae => Some("NumpadDecimal"),
        0xffaf => Some("NumpadDivide"),
        0xffb0 => Some("Numpad0"),
        0xffb1 => Some("Numpad1"),
        0xffb2 => Some("Numpad2"),
        0xffb3 => Some("Numpad3"),
        0xffb4 => Some("Numpad4"),
        0xffb5 => Some("Numpad5"),
        0xffb6 => Some("Numpad6"),
        0xffb7 => Some("Numpad7"),
        0xffb8 => Some("Numpad8"),
        0xffb9 => Some("Numpad9"),
        0xffbd => Some("NumpadEqual"),

        // XF86 navigation / media
        0x1008_ff11 => Some("VolumeDown"),
        0x1008_ff12 => Some("AudioMute"),
        0x1008_ff13 => Some("VolumeUp"),
        0x1008_ff14 => Some("MediaPlayPause"),
        0x1008_ff15 => Some("MediaStop"),
        0x1008_ff16 => Some("MediaPrev"),
        0x1008_ff17 => Some("MediaNext"),
        0x1008_ff18 => Some("AcHome"),
        0x1008_ff26 => Some("AcBack"),
        0x1008_ff27 => Some("AcForward"),
        0x1008_ff29 => Some("AcRefresh"),

        // Russian ЙЦУКЕН and Ukrainian X11 Cyrillic keysyms -> physical US-QWERTY tokens
        0x06a3 | 0x06b3 | 0x06ad | 0x06bd => Some("Backquote"),
        0x06ca | 0x06ea => Some("Q"),
        0x06c3 | 0x06e3 => Some("W"),
        0x06d5 | 0x06f5 => Some("E"),
        0x06cb | 0x06eb => Some("R"),
        0x06c5 | 0x06e5 => Some("T"),
        0x06ce | 0x06ee => Some("Y"),
        0x06c7 | 0x06e7 => Some("U"),
        0x06db | 0x06fb => Some("I"),
        0x06dd | 0x06fd => Some("O"),
        0x06da | 0x06fa => Some("P"),
        0x06c8 | 0x06e8 => Some("BracketLeft"),
        0x06df | 0x06ff | 0x06a7 | 0x06b7 => Some("BracketRight"),
        0x06c6 | 0x06e6 => Some("A"),
        0x06d9 | 0x06f9 | 0x06a6 | 0x06b6 => Some("S"),
        0x06d7 | 0x06f7 => Some("D"),
        0x06c1 | 0x06e1 => Some("F"),
        0x06d0 | 0x06f0 => Some("G"),
        0x06d2 | 0x06f2 => Some("H"),
        0x06cf | 0x06ef => Some("J"),
        0x06cc | 0x06ec => Some("K"),
        0x06c4 | 0x06e4 => Some("L"),
        0x06d6 | 0x06f6 => Some("Semicolon"),
        0x06dc | 0x06fc | 0x06a4 | 0x06b4 => Some("Quote"),
        0x06d1 | 0x06f1 => Some("Z"),
        0x06de | 0x06fe => Some("X"),
        0x06d3 | 0x06f3 => Some("C"),
        0x06cd | 0x06ed => Some("V"),
        0x06c9 | 0x06e9 => Some("B"),
        0x06d4 | 0x06f4 => Some("N"),
        0x06d8 | 0x06f8 => Some("M"),
        0x06c2 | 0x06e2 => Some("Comma"),
        0x06c0 | 0x06e0 => Some("Period"),
        _ => None,
    }
}

/// Resolves a GTK/XKB hardware key event `(keycode, keyval)` into a layout-independent
/// US-QWERTY canonical key token, preferring physical evdev scancode over layout keysym.
pub fn gdk_event_to_canonical(keycode: u32, keyval: u32) -> Option<&'static str> {
    evdev_to_qnum(keycode.saturating_sub(8))
        .and_then(qnum_to_canonical)
        .or_else(|| gdk_keyval_to_canonical(keyval))
}

/// Maps an X11/GDK keyval directly to QEMU `qnum`.
pub fn gdk_keyval_to_qnum(keyval: u32) -> Option<u32> {
    gdk_keyval_to_canonical(keyval).and_then(canonical_name_to_qnum)
}

/// Maps printable ASCII Latin X11/GDK keyvals (`0x0020..=0x007e`) to their layout-resolved
/// QEMU `qnum` (e.g. AZERTY `a`/`z`, QWERTZ `y`/`z`), returning `None` for non-ASCII keysyms.
pub fn gdk_ascii_keyval_to_qnum(keyval: u32) -> Option<u32> {
    if (0x0020..=0x007e).contains(&keyval) {
        gdk_keyval_to_qnum(keyval)
    } else {
        None
    }
}

/// Returns `true` for left/right Windows / Super / Meta keys (`0xdb`, `0xdc`) which must not
/// be forwarded to Android (where Meta minimizes or leaves the active app).
pub const fn is_host_meta_qnum(qnum: u32) -> bool {
    matches!(qnum, 0xdb | 0xdc)
}

/// Reverse lookup from QEMU `qnum` to canonical key name.
pub fn qnum_to_canonical(qnum: u32) -> Option<&'static str> {
    match qnum {
        0x01 => Some("Escape"),
        0x02 => Some("Digit1"),
        0x03 => Some("Digit2"),
        0x04 => Some("Digit3"),
        0x05 => Some("Digit4"),
        0x06 => Some("Digit5"),
        0x07 => Some("Digit6"),
        0x08 => Some("Digit7"),
        0x09 => Some("Digit8"),
        0x0a => Some("Digit9"),
        0x0b => Some("Digit0"),
        0x0c => Some("Minus"),
        0x0d => Some("Equal"),
        0x0e => Some("Backspace"),
        0x0f => Some("Tab"),
        0x10 => Some("Q"),
        0x11 => Some("W"),
        0x12 => Some("E"),
        0x13 => Some("R"),
        0x14 => Some("T"),
        0x15 => Some("Y"),
        0x16 => Some("U"),
        0x17 => Some("I"),
        0x18 => Some("O"),
        0x19 => Some("P"),
        0x1a => Some("BracketLeft"),
        0x1b => Some("BracketRight"),
        0x1c => Some("Enter"),
        0x1d => Some("ControlLeft"),
        0x1e => Some("A"),
        0x1f => Some("S"),
        0x20 => Some("D"),
        0x21 => Some("F"),
        0x22 => Some("G"),
        0x23 => Some("H"),
        0x24 => Some("J"),
        0x25 => Some("K"),
        0x26 => Some("L"),
        0x27 => Some("Semicolon"),
        0x28 => Some("Quote"),
        0x29 => Some("Backquote"),
        0x2a => Some("ShiftLeft"),
        0x2b => Some("Backslash"),
        0x2c => Some("Z"),
        0x2d => Some("X"),
        0x2e => Some("C"),
        0x2f => Some("V"),
        0x30 => Some("B"),
        0x31 => Some("N"),
        0x32 => Some("M"),
        0x33 => Some("Comma"),
        0x34 => Some("Period"),
        0x35 => Some("Slash"),
        0x36 => Some("ShiftRight"),
        0x37 => Some("NumpadMultiply"),
        0x38 => Some("AltLeft"),
        0x39 => Some("Space"),
        0x3a => Some("CapsLock"),
        0x3b => Some("F1"),
        0x3c => Some("F2"),
        0x3d => Some("F3"),
        0x3e => Some("F4"),
        0x3f => Some("F5"),
        0x40 => Some("F6"),
        0x41 => Some("F7"),
        0x42 => Some("F8"),
        0x43 => Some("F9"),
        0x44 => Some("F10"),
        0x45 => Some("NumLock"),
        0x46 => Some("ScrollLock"),
        0x47 => Some("Numpad7"),
        0x48 => Some("Numpad8"),
        0x49 => Some("Numpad9"),
        0x4a => Some("NumpadSubtract"),
        0x4b => Some("Numpad4"),
        0x4c => Some("Numpad5"),
        0x4d => Some("Numpad6"),
        0x4e => Some("NumpadAdd"),
        0x4f => Some("Numpad1"),
        0x50 => Some("Numpad2"),
        0x51 => Some("Numpad3"),
        0x52 => Some("Numpad0"),
        0x53 => Some("NumpadDecimal"),
        0x54 => Some("PrintScreen"),
        0x57 => Some("F11"),
        0x58 => Some("F12"),
        0x8b => Some("AndroidRecent"),
        0x9c => Some("NumpadEnter"),
        0x9d => Some("ControlRight"),
        0xb5 => Some("NumpadDivide"),
        0xb8 => Some("AltRight"),
        0xc6 => Some("Pause"),
        0xc7 => Some("Home"),
        0xc8 => Some("ArrowUp"),
        0xc9 => Some("PageUp"),
        0xcb => Some("ArrowLeft"),
        0xcd => Some("ArrowRight"),
        0xcf => Some("End"),
        0xd0 => Some("ArrowDown"),
        0xd1 => Some("PageDown"),
        0xd2 => Some("Insert"),
        0xd3 => Some("Delete"),
        0xdb => Some("MetaLeft"),
        0xdc => Some("MetaRight"),
        0xdd => Some("Menu"),
        _ => None,
    }
}

/// Canonicalizes a persisted binding token (including combos and legacy `Cyrillic_*` names)
/// to its US-QWERTY canonical casing while preserving `mouse:*` and `gamepad:*` tokens.
pub fn canonicalize_binding_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("mouse:") {
        let btn = match rest {
            "lmb" | "left" | "button1" => "left",
            "rmb" | "right" | "button3" => "right",
            "mmb" | "middle" | "button2" => "middle",
            "x1" | "aux1" | "back" | "button4" => "x1",
            "x2" | "aux2" | "forward" | "button5" => "x2",
            "wheel_up" | "wheelup" => "wheel_up",
            "wheel_down" | "wheeldown" => "wheel_down",
            other => other,
        };
        return format!("mouse:{btn}");
    }
    if lower.starts_with("gamepad") {
        return lower.replace('-', "_");
    }
    match lower.as_str() {
        "mouseright" | "rmb" => return "mouse:right".to_string(),
        "mouseleft" | "lmb" => return "mouse:left".to_string(),
        "mousemiddle" | "mmb" => return "mouse:middle".to_string(),
        "mousex1" => return "mouse:x1".to_string(),
        "mousex2" => return "mouse:x2".to_string(),
        "+" => return "Equal".to_string(),
        _ => {}
    }
    if trimmed.contains('+') {
        let parts: Vec<String> = trimmed
            .split('+')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(canonicalize_binding_token)
            .collect();
        if !parts.is_empty() {
            return parts.join("+");
        }
    }
    if let Some(qnum) = canonical_name_to_qnum(trimmed) {
        if let Some(canon) = qnum_to_canonical(qnum) {
            return canon.to_string();
        }
    }
    trimmed.to_string()
}

/// Reverse lookup from QEMU `qnum` to lowercase normalized binding token (zero allocation).
pub fn qnum_to_normalized(qnum: u32) -> Option<&'static str> {
    match qnum {
        0x01 => Some("escape"),
        0x02 => Some("digit1"),
        0x03 => Some("digit2"),
        0x04 => Some("digit3"),
        0x05 => Some("digit4"),
        0x06 => Some("digit5"),
        0x07 => Some("digit6"),
        0x08 => Some("digit7"),
        0x09 => Some("digit8"),
        0x0a => Some("digit9"),
        0x0b => Some("digit0"),
        0x0c => Some("minus"),
        0x0d => Some("equal"),
        0x0e => Some("backspace"),
        0x0f => Some("tab"),
        0x10 => Some("q"),
        0x11 => Some("w"),
        0x12 => Some("e"),
        0x13 => Some("r"),
        0x14 => Some("t"),
        0x15 => Some("y"),
        0x16 => Some("u"),
        0x17 => Some("i"),
        0x18 => Some("o"),
        0x19 => Some("p"),
        0x1a => Some("bracketleft"),
        0x1b => Some("bracketright"),
        0x1c => Some("enter"),
        0x1d => Some("controlleft"),
        0x1e => Some("a"),
        0x1f => Some("s"),
        0x20 => Some("d"),
        0x21 => Some("f"),
        0x22 => Some("g"),
        0x23 => Some("h"),
        0x24 => Some("j"),
        0x25 => Some("k"),
        0x26 => Some("l"),
        0x27 => Some("semicolon"),
        0x28 => Some("quote"),
        0x29 => Some("backquote"),
        0x2a => Some("shiftleft"),
        0x2b => Some("backslash"),
        0x2c => Some("z"),
        0x2d => Some("x"),
        0x2e => Some("c"),
        0x2f => Some("v"),
        0x30 => Some("b"),
        0x31 => Some("n"),
        0x32 => Some("m"),
        0x33 => Some("comma"),
        0x34 => Some("period"),
        0x35 => Some("slash"),
        0x36 => Some("shiftright"),
        0x37 => Some("numpadmultiply"),
        0x38 => Some("altleft"),
        0x39 => Some("space"),
        0x3a => Some("capslock"),
        0x3b => Some("f1"),
        0x3c => Some("f2"),
        0x3d => Some("f3"),
        0x3e => Some("f4"),
        0x3f => Some("f5"),
        0x40 => Some("f6"),
        0x41 => Some("f7"),
        0x42 => Some("f8"),
        0x43 => Some("f9"),
        0x44 => Some("f10"),
        0x45 => Some("numlock"),
        0x46 => Some("scrolllock"),
        0x47 => Some("numpad7"),
        0x48 => Some("numpad8"),
        0x49 => Some("numpad9"),
        0x4a => Some("numpadsubtract"),
        0x4b => Some("numpad4"),
        0x4c => Some("numpad5"),
        0x4d => Some("numpad6"),
        0x4e => Some("numpadadd"),
        0x4f => Some("numpad1"),
        0x50 => Some("numpad2"),
        0x51 => Some("numpad3"),
        0x52 => Some("numpad0"),
        0x53 => Some("numpaddecimal"),
        0x54 => Some("printscreen"),
        0x57 => Some("f11"),
        0x58 => Some("f12"),
        0x8b => Some("androidrecent"),
        0x9c => Some("numpadenter"),
        0x9d => Some("controlright"),
        0xb5 => Some("numpaddivide"),
        0xb8 => Some("altright"),
        0xc6 => Some("pause"),
        0xc7 => Some("home"),
        0xc8 => Some("arrowup"),
        0xc9 => Some("pageup"),
        0xcb => Some("arrowleft"),
        0xcd => Some("arrowright"),
        0xcf => Some("end"),
        0xd0 => Some("arrowdown"),
        0xd1 => Some("pagedown"),
        0xd2 => Some("insert"),
        0xd3 => Some("delete"),
        0xdb => Some("metaleft"),
        0xdc => Some("metaright"),
        0xdd => Some("menu"),
        _ => None,
    }
}

/// Zero-allocation variant of [`normalize_binding_token`] returning `Cow::Borrowed` for all
/// standard keyboard keys and mouse tokens.
pub fn normalize_binding_token_cow(raw: &str) -> Cow<'static, str> {
    let trimmed = raw.trim();
    if let Some(qnum) = canonical_name_to_qnum(trimmed) {
        if let Some(norm) = qnum_to_normalized(qnum) {
            return Cow::Borrowed(norm);
        }
    }
    if trimmed.is_ascii() {
        let mut stack_buf = [0u8; 64];
        if trimmed.len() <= stack_buf.len() {
            for (dst, &b) in stack_buf.iter_mut().zip(trimmed.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            if let Ok(lower) = std::str::from_utf8(&stack_buf[..trimmed.len()]) {
                if let Some(rest) = lower.strip_prefix("mouse:") {
                    return match rest {
                        "lmb" | "left" | "button1" => Cow::Borrowed("mouse:left"),
                        "rmb" | "right" | "button3" => Cow::Borrowed("mouse:right"),
                        "mmb" | "middle" | "button2" => Cow::Borrowed("mouse:middle"),
                        "x1" | "aux1" | "back" | "button4" => Cow::Borrowed("mouse:x1"),
                        "x2" | "aux2" | "forward" | "button5" => Cow::Borrowed("mouse:x2"),
                        "wheel_up" | "wheelup" => Cow::Borrowed("mouse:wheel_up"),
                        "wheel_down" | "wheeldown" => Cow::Borrowed("mouse:wheel_down"),
                        other => Cow::Owned(format!("mouse:{other}")),
                    };
                }
                if lower.starts_with("gamepad") {
                    return Cow::Owned(lower.replace('-', "_"));
                }
                match lower {
                    "mouseright" | "rmb" => return Cow::Borrowed("mouse:right"),
                    "mouseleft" | "lmb" => return Cow::Borrowed("mouse:left"),
                    "mousemiddle" | "mmb" => return Cow::Borrowed("mouse:middle"),
                    "mousex1" => return Cow::Borrowed("mouse:x1"),
                    "mousex2" => return Cow::Borrowed("mouse:x2"),
                    _ => {}
                }
            }
        }
    }
    Cow::Owned(normalize_binding_token(trimmed))
}

/// Normalizes a binding token (keyboard, mouse, or gamepad) into lowercase canonical form
/// for fast matching inside the keymapper engine.
pub fn normalize_binding_token(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("mouse:") {
        let btn = match rest {
            "lmb" | "left" | "button1" => "left",
            "rmb" | "right" | "button3" => "right",
            "mmb" | "middle" | "button2" => "middle",
            "x1" | "aux1" | "back" | "button4" => "x1",
            "x2" | "aux2" | "forward" | "button5" => "x2",
            "wheel_up" | "wheelup" => "wheel_up",
            "wheel_down" | "wheeldown" => "wheel_down",
            other => other,
        };
        return format!("mouse:{btn}");
    }
    if lower.starts_with("gamepad") {
        return lower.replace('-', "_");
    }
    match lower.as_str() {
        "mouseright" | "rmb" => return "mouse:right".to_string(),
        "mouseleft" | "lmb" => return "mouse:left".to_string(),
        "mousemiddle" | "mmb" => return "mouse:middle".to_string(),
        "mousex1" => return "mouse:x1".to_string(),
        "mousex2" => return "mouse:x2".to_string(),
        _ => {}
    }
    if let Some(qnum) = canonical_name_to_qnum(trimmed) {
        if let Some(canon) = qnum_to_normalized(qnum) {
            return canon.to_string();
        }
    }
    normalize_key_lookup(trimmed)
}

/// Splits a binding string like `"Shift+1"` or `"Ctrl + E"` into normalized parts.
pub fn parse_combo_tokens(raw: &str) -> Vec<String> {
    if raw.trim() == "+" {
        return vec![normalize_binding_token("+")];
    }
    let parts: Vec<String> = raw
        .split('+')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(normalize_binding_token)
        .collect();
    if parts.is_empty() {
        vec![]
    } else {
        parts
    }
}

/// Matches a raw combo part (possibly generic like `"shift"`, `"ctrl"`, `"alt"`, `"meta"`)
/// against a canonical pressed token (e.g., `"shiftleft"` or `"shiftright"`).
pub fn token_matches(pattern: &str, pressed: &str) -> bool {
    if pattern == pressed {
        return true;
    }
    match pattern {
        "shift" => matches!(pressed, "shiftleft" | "shiftright"),
        "ctrl" | "control" => matches!(pressed, "controlleft" | "controlright"),
        "alt" => matches!(pressed, "altleft" | "altright"),
        "meta" | "super" => matches!(pressed, "metaleft" | "metaright"),
        _ => false,
    }
}

/// Zero-allocation ASCII normalizer into a stack buffer (strips `KEY_`, `_`, `-`, spaces).
fn normalize_key_lookup_buf<'a>(raw: &str, buf: &'a mut [u8; 64]) -> Option<&'a str> {
    let trimmed = raw.trim();
    if !trimmed.is_ascii() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let start = if bytes.len() >= 4
        && bytes[0].eq_ignore_ascii_case(&b'k')
        && bytes[1].eq_ignore_ascii_case(&b'e')
        && bytes[2].eq_ignore_ascii_case(&b'y')
        && bytes[3] == b'_'
    {
        4
    } else {
        0
    };
    let mut len = 0usize;
    for &b in &bytes[start..] {
        if b != b'_' && b != b'-' && b != b' ' {
            if len >= buf.len() {
                return None;
            }
            buf[len] = b.to_ascii_lowercase();
            len += 1;
        }
    }
    std::str::from_utf8(&buf[..len]).ok()
}

/// Strips optional `KEY_` prefix, underscores, hyphens, and spaces for lookup.
fn normalize_key_lookup(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("key_").unwrap_or(&lower);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        if ch != '_' && ch != '-' && ch != ' ' {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qnum_to_normalized_matches_qnum_to_canonical_lowercase() {
        for qnum in 0u32..=0xff {
            let expected = qnum_to_canonical(qnum).map(str::to_ascii_lowercase);
            let actual = qnum_to_normalized(qnum).map(str::to_string);
            assert_eq!(actual, expected, "mismatch for qnum {qnum:#x}");
        }
    }

    #[test]
    fn normalize_binding_token_cow_borrows_standard_keys_and_mouse_tokens() {
        for raw in ["W", "ShiftLeft", "F1", "Space", "Digit4", "mouse:left", "RMB", "Escape"] {
            let cow = normalize_binding_token_cow(raw);
            assert!(
                matches!(cow, Cow::Borrowed(_)),
                "expected zero-alloc Cow::Borrowed for {raw}, got {cow:?}"
            );
            assert_eq!(cow.as_ref(), normalize_binding_token(raw));
        }
    }
}
