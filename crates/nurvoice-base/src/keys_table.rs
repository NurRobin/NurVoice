// Generated from the KeyCode table of the evdev crate 0.13.2 (src/scancodes.rs), which
// follows linux/input-event-codes.h. Order matters: the first entry for a code is its
// display name, as in evdev's Debug output; later entries are aliases.

use super::Key;

#[allow(non_upper_case_globals)]
impl Key {
    pub const KEY_RESERVED: Key = Key(0x0);
    pub const KEY_ESC: Key = Key(0x1);
    pub const KEY_1: Key = Key(0x2);
    pub const KEY_2: Key = Key(0x3);
    pub const KEY_3: Key = Key(0x4);
    pub const KEY_4: Key = Key(0x5);
    pub const KEY_5: Key = Key(0x6);
    pub const KEY_6: Key = Key(0x7);
    pub const KEY_7: Key = Key(0x8);
    pub const KEY_8: Key = Key(0x9);
    pub const KEY_9: Key = Key(0xa);
    pub const KEY_0: Key = Key(0xb);
    pub const KEY_MINUS: Key = Key(0xc);
    pub const KEY_EQUAL: Key = Key(0xd);
    pub const KEY_BACKSPACE: Key = Key(0xe);
    pub const KEY_TAB: Key = Key(0xf);
    pub const KEY_Q: Key = Key(0x10);
    pub const KEY_W: Key = Key(0x11);
    pub const KEY_E: Key = Key(0x12);
    pub const KEY_R: Key = Key(0x13);
    pub const KEY_T: Key = Key(0x14);
    pub const KEY_Y: Key = Key(0x15);
    pub const KEY_U: Key = Key(0x16);
    pub const KEY_I: Key = Key(0x17);
    pub const KEY_O: Key = Key(0x18);
    pub const KEY_P: Key = Key(0x19);
    pub const KEY_LEFTBRACE: Key = Key(0x1a);
    pub const KEY_RIGHTBRACE: Key = Key(0x1b);
    pub const KEY_ENTER: Key = Key(0x1c);
    pub const KEY_LEFTCTRL: Key = Key(0x1d);
    pub const KEY_A: Key = Key(0x1e);
    pub const KEY_S: Key = Key(0x1f);
    pub const KEY_D: Key = Key(0x20);
    pub const KEY_F: Key = Key(0x21);
    pub const KEY_G: Key = Key(0x22);
    pub const KEY_H: Key = Key(0x23);
    pub const KEY_J: Key = Key(0x24);
    pub const KEY_K: Key = Key(0x25);
    pub const KEY_L: Key = Key(0x26);
    pub const KEY_SEMICOLON: Key = Key(0x27);
    pub const KEY_APOSTROPHE: Key = Key(0x28);
    pub const KEY_GRAVE: Key = Key(0x29);
    pub const KEY_LEFTSHIFT: Key = Key(0x2a);
    pub const KEY_BACKSLASH: Key = Key(0x2b);
    pub const KEY_Z: Key = Key(0x2c);
    pub const KEY_X: Key = Key(0x2d);
    pub const KEY_C: Key = Key(0x2e);
    pub const KEY_V: Key = Key(0x2f);
    pub const KEY_B: Key = Key(0x30);
    pub const KEY_N: Key = Key(0x31);
    pub const KEY_M: Key = Key(0x32);
    pub const KEY_COMMA: Key = Key(0x33);
    pub const KEY_DOT: Key = Key(0x34);
    pub const KEY_SLASH: Key = Key(0x35);
    pub const KEY_RIGHTSHIFT: Key = Key(0x36);
    pub const KEY_KPASTERISK: Key = Key(0x37);
    pub const KEY_LEFTALT: Key = Key(0x38);
    pub const KEY_SPACE: Key = Key(0x39);
    pub const KEY_CAPSLOCK: Key = Key(0x3a);
    pub const KEY_F1: Key = Key(0x3b);
    pub const KEY_F2: Key = Key(0x3c);
    pub const KEY_F3: Key = Key(0x3d);
    pub const KEY_F4: Key = Key(0x3e);
    pub const KEY_F5: Key = Key(0x3f);
    pub const KEY_F6: Key = Key(0x40);
    pub const KEY_F7: Key = Key(0x41);
    pub const KEY_F8: Key = Key(0x42);
    pub const KEY_F9: Key = Key(0x43);
    pub const KEY_F10: Key = Key(0x44);
    pub const KEY_NUMLOCK: Key = Key(0x45);
    pub const KEY_SCROLLLOCK: Key = Key(0x46);
    pub const KEY_KP7: Key = Key(0x47);
    pub const KEY_KP8: Key = Key(0x48);
    pub const KEY_KP9: Key = Key(0x49);
    pub const KEY_KPMINUS: Key = Key(0x4a);
    pub const KEY_KP4: Key = Key(0x4b);
    pub const KEY_KP5: Key = Key(0x4c);
    pub const KEY_KP6: Key = Key(0x4d);
    pub const KEY_KPPLUS: Key = Key(0x4e);
    pub const KEY_KP1: Key = Key(0x4f);
    pub const KEY_KP2: Key = Key(0x50);
    pub const KEY_KP3: Key = Key(0x51);
    pub const KEY_KP0: Key = Key(0x52);
    pub const KEY_KPDOT: Key = Key(0x53);
    pub const KEY_ZENKAKUHANKAKU: Key = Key(0x55);
    pub const KEY_102ND: Key = Key(0x56);
    pub const KEY_F11: Key = Key(0x57);
    pub const KEY_F12: Key = Key(0x58);
    pub const KEY_RO: Key = Key(0x59);
    pub const KEY_KATAKANA: Key = Key(0x5a);
    pub const KEY_HIRAGANA: Key = Key(0x5b);
    pub const KEY_HENKAN: Key = Key(0x5c);
    pub const KEY_KATAKANAHIRAGANA: Key = Key(0x5d);
    pub const KEY_MUHENKAN: Key = Key(0x5e);
    pub const KEY_KPJPCOMMA: Key = Key(0x5f);
    pub const KEY_KPENTER: Key = Key(0x60);
    pub const KEY_RIGHTCTRL: Key = Key(0x61);
    pub const KEY_KPSLASH: Key = Key(0x62);
    pub const KEY_SYSRQ: Key = Key(0x63);
    pub const KEY_RIGHTALT: Key = Key(0x64);
    pub const KEY_LINEFEED: Key = Key(0x65);
    pub const KEY_HOME: Key = Key(0x66);
    pub const KEY_UP: Key = Key(0x67);
    pub const KEY_PAGEUP: Key = Key(0x68);
    pub const KEY_LEFT: Key = Key(0x69);
    pub const KEY_RIGHT: Key = Key(0x6a);
    pub const KEY_END: Key = Key(0x6b);
    pub const KEY_DOWN: Key = Key(0x6c);
    pub const KEY_PAGEDOWN: Key = Key(0x6d);
    pub const KEY_INSERT: Key = Key(0x6e);
    pub const KEY_DELETE: Key = Key(0x6f);
    pub const KEY_MACRO: Key = Key(0x70);
    pub const KEY_MUTE: Key = Key(0x71);
    pub const KEY_VOLUMEDOWN: Key = Key(0x72);
    pub const KEY_VOLUMEUP: Key = Key(0x73);
    pub const KEY_POWER: Key = Key(0x74);
    pub const KEY_KPEQUAL: Key = Key(0x75);
    pub const KEY_KPPLUSMINUS: Key = Key(0x76);
    pub const KEY_PAUSE: Key = Key(0x77);
    pub const KEY_SCALE: Key = Key(0x78);
    pub const KEY_KPCOMMA: Key = Key(0x79);
    pub const KEY_HANGEUL: Key = Key(0x7a);
    pub const KEY_HANJA: Key = Key(0x7b);
    pub const KEY_YEN: Key = Key(0x7c);
    pub const KEY_LEFTMETA: Key = Key(0x7d);
    pub const KEY_RIGHTMETA: Key = Key(0x7e);
    pub const KEY_COMPOSE: Key = Key(0x7f);
    pub const KEY_STOP: Key = Key(0x80);
    pub const KEY_AGAIN: Key = Key(0x81);
    pub const KEY_PROPS: Key = Key(0x82);
    pub const KEY_UNDO: Key = Key(0x83);
    pub const KEY_FRONT: Key = Key(0x84);
    pub const KEY_COPY: Key = Key(0x85);
    pub const KEY_OPEN: Key = Key(0x86);
    pub const KEY_PASTE: Key = Key(0x87);
    pub const KEY_FIND: Key = Key(0x88);
    pub const KEY_CUT: Key = Key(0x89);
    pub const KEY_HELP: Key = Key(0x8a);
    pub const KEY_MENU: Key = Key(0x8b);
    pub const KEY_CALC: Key = Key(0x8c);
    pub const KEY_SETUP: Key = Key(0x8d);
    pub const KEY_SLEEP: Key = Key(0x8e);
    pub const KEY_WAKEUP: Key = Key(0x8f);
    pub const KEY_FILE: Key = Key(0x90);
    pub const KEY_SENDFILE: Key = Key(0x91);
    pub const KEY_DELETEFILE: Key = Key(0x92);
    pub const KEY_XFER: Key = Key(0x93);
    pub const KEY_PROG1: Key = Key(0x94);
    pub const KEY_PROG2: Key = Key(0x95);
    pub const KEY_WWW: Key = Key(0x96);
    pub const KEY_MSDOS: Key = Key(0x97);
    pub const KEY_COFFEE: Key = Key(0x98);
    pub const KEY_DIRECTION: Key = Key(0x99);
    pub const KEY_ROTATE_DISPLAY: Key = Key(0x99);
    pub const KEY_CYCLEWINDOWS: Key = Key(0x9a);
    pub const KEY_MAIL: Key = Key(0x9b);
    pub const KEY_BOOKMARKS: Key = Key(0x9c);
    pub const KEY_COMPUTER: Key = Key(0x9d);
    pub const KEY_BACK: Key = Key(0x9e);
    pub const KEY_FORWARD: Key = Key(0x9f);
    pub const KEY_CLOSECD: Key = Key(0xa0);
    pub const KEY_EJECTCD: Key = Key(0xa1);
    pub const KEY_EJECTCLOSECD: Key = Key(0xa2);
    pub const KEY_NEXTSONG: Key = Key(0xa3);
    pub const KEY_PLAYPAUSE: Key = Key(0xa4);
    pub const KEY_PREVIOUSSONG: Key = Key(0xa5);
    pub const KEY_STOPCD: Key = Key(0xa6);
    pub const KEY_RECORD: Key = Key(0xa7);
    pub const KEY_REWIND: Key = Key(0xa8);
    pub const KEY_PHONE: Key = Key(0xa9);
    pub const KEY_ISO: Key = Key(0xaa);
    pub const KEY_CONFIG: Key = Key(0xab);
    pub const KEY_HOMEPAGE: Key = Key(0xac);
    pub const KEY_REFRESH: Key = Key(0xad);
    pub const KEY_EXIT: Key = Key(0xae);
    pub const KEY_MOVE: Key = Key(0xaf);
    pub const KEY_EDIT: Key = Key(0xb0);
    pub const KEY_SCROLLUP: Key = Key(0xb1);
    pub const KEY_SCROLLDOWN: Key = Key(0xb2);
    pub const KEY_KPLEFTPAREN: Key = Key(0xb3);
    pub const KEY_KPRIGHTPAREN: Key = Key(0xb4);
    pub const KEY_NEW: Key = Key(0xb5);
    pub const KEY_REDO: Key = Key(0xb6);
    pub const KEY_F13: Key = Key(0xb7);
    pub const KEY_F14: Key = Key(0xb8);
    pub const KEY_F15: Key = Key(0xb9);
    pub const KEY_F16: Key = Key(0xba);
    pub const KEY_F17: Key = Key(0xbb);
    pub const KEY_F18: Key = Key(0xbc);
    pub const KEY_F19: Key = Key(0xbd);
    pub const KEY_F20: Key = Key(0xbe);
    pub const KEY_F21: Key = Key(0xbf);
    pub const KEY_F22: Key = Key(0xc0);
    pub const KEY_F23: Key = Key(0xc1);
    pub const KEY_F24: Key = Key(0xc2);
    pub const KEY_PLAYCD: Key = Key(0xc8);
    pub const KEY_PAUSECD: Key = Key(0xc9);
    pub const KEY_PROG3: Key = Key(0xca);
    pub const KEY_PROG4: Key = Key(0xcb);
    pub const KEY_DASHBOARD: Key = Key(0xcc);
    pub const KEY_SUSPEND: Key = Key(0xcd);
    pub const KEY_CLOSE: Key = Key(0xce);
    pub const KEY_PLAY: Key = Key(0xcf);
    pub const KEY_FASTFORWARD: Key = Key(0xd0);
    pub const KEY_BASSBOOST: Key = Key(0xd1);
    pub const KEY_PRINT: Key = Key(0xd2);
    pub const KEY_HP: Key = Key(0xd3);
    pub const KEY_CAMERA: Key = Key(0xd4);
    pub const KEY_SOUND: Key = Key(0xd5);
    pub const KEY_QUESTION: Key = Key(0xd6);
    pub const KEY_EMAIL: Key = Key(0xd7);
    pub const KEY_CHAT: Key = Key(0xd8);
    pub const KEY_SEARCH: Key = Key(0xd9);
    pub const KEY_CONNECT: Key = Key(0xda);
    pub const KEY_FINANCE: Key = Key(0xdb);
    pub const KEY_SPORT: Key = Key(0xdc);
    pub const KEY_SHOP: Key = Key(0xdd);
    pub const KEY_ALTERASE: Key = Key(0xde);
    pub const KEY_CANCEL: Key = Key(0xdf);
    pub const KEY_BRIGHTNESSDOWN: Key = Key(0xe0);
    pub const KEY_BRIGHTNESSUP: Key = Key(0xe1);
    pub const KEY_MEDIA: Key = Key(0xe2);
    pub const KEY_SWITCHVIDEOMODE: Key = Key(0xe3);
    pub const KEY_KBDILLUMTOGGLE: Key = Key(0xe4);
    pub const KEY_KBDILLUMDOWN: Key = Key(0xe5);
    pub const KEY_KBDILLUMUP: Key = Key(0xe6);
    pub const KEY_SEND: Key = Key(0xe7);
    pub const KEY_REPLY: Key = Key(0xe8);
    pub const KEY_FORWARDMAIL: Key = Key(0xe9);
    pub const KEY_SAVE: Key = Key(0xea);
    pub const KEY_DOCUMENTS: Key = Key(0xeb);
    pub const KEY_BATTERY: Key = Key(0xec);
    pub const KEY_BLUETOOTH: Key = Key(0xed);
    pub const KEY_WLAN: Key = Key(0xee);
    pub const KEY_UWB: Key = Key(0xef);
    pub const KEY_UNKNOWN: Key = Key(0xf0);
    pub const KEY_VIDEO_NEXT: Key = Key(0xf1);
    pub const KEY_VIDEO_PREV: Key = Key(0xf2);
    pub const KEY_BRIGHTNESS_CYCLE: Key = Key(0xf3);
    pub const KEY_BRIGHTNESS_AUTO: Key = Key(0xf4);
    pub const KEY_DISPLAY_OFF: Key = Key(0xf5);
    pub const KEY_WWAN: Key = Key(0xf6);
    pub const KEY_RFKILL: Key = Key(0xf7);
    pub const KEY_MICMUTE: Key = Key(0xf8);
    pub const KEY_OK: Key = Key(0x160);
    pub const KEY_SELECT: Key = Key(0x161);
    pub const KEY_GOTO: Key = Key(0x162);
    pub const KEY_CLEAR: Key = Key(0x163);
    pub const KEY_POWER2: Key = Key(0x164);
    pub const KEY_OPTION: Key = Key(0x165);
    pub const KEY_INFO: Key = Key(0x166);
    pub const KEY_TIME: Key = Key(0x167);
    pub const KEY_VENDOR: Key = Key(0x168);
    pub const KEY_ARCHIVE: Key = Key(0x169);
    pub const KEY_PROGRAM: Key = Key(0x16a);
    pub const KEY_CHANNEL: Key = Key(0x16b);
    pub const KEY_FAVORITES: Key = Key(0x16c);
    pub const KEY_EPG: Key = Key(0x16d);
    pub const KEY_PVR: Key = Key(0x16e);
    pub const KEY_MHP: Key = Key(0x16f);
    pub const KEY_LANGUAGE: Key = Key(0x170);
    pub const KEY_TITLE: Key = Key(0x171);
    pub const KEY_SUBTITLE: Key = Key(0x172);
    pub const KEY_ANGLE: Key = Key(0x173);
    pub const KEY_ZOOM: Key = Key(0x174);
    pub const KEY_FULL_SCREEN: Key = Key(0x174);
    pub const KEY_MODE: Key = Key(0x175);
    pub const KEY_KEYBOARD: Key = Key(0x176);
    pub const KEY_SCREEN: Key = Key(0x177);
    pub const KEY_PC: Key = Key(0x178);
    pub const KEY_TV: Key = Key(0x179);
    pub const KEY_TV2: Key = Key(0x17a);
    pub const KEY_VCR: Key = Key(0x17b);
    pub const KEY_VCR2: Key = Key(0x17c);
    pub const KEY_SAT: Key = Key(0x17d);
    pub const KEY_SAT2: Key = Key(0x17e);
    pub const KEY_CD: Key = Key(0x17f);
    pub const KEY_TAPE: Key = Key(0x180);
    pub const KEY_RADIO: Key = Key(0x181);
    pub const KEY_TUNER: Key = Key(0x182);
    pub const KEY_PLAYER: Key = Key(0x183);
    pub const KEY_TEXT: Key = Key(0x184);
    pub const KEY_DVD: Key = Key(0x185);
    pub const KEY_AUX: Key = Key(0x186);
    pub const KEY_MP3: Key = Key(0x187);
    pub const KEY_AUDIO: Key = Key(0x188);
    pub const KEY_VIDEO: Key = Key(0x189);
    pub const KEY_DIRECTORY: Key = Key(0x18a);
    pub const KEY_LIST: Key = Key(0x18b);
    pub const KEY_MEMO: Key = Key(0x18c);
    pub const KEY_CALENDAR: Key = Key(0x18d);
    pub const KEY_RED: Key = Key(0x18e);
    pub const KEY_GREEN: Key = Key(0x18f);
    pub const KEY_YELLOW: Key = Key(0x190);
    pub const KEY_BLUE: Key = Key(0x191);
    pub const KEY_CHANNELUP: Key = Key(0x192);
    pub const KEY_CHANNELDOWN: Key = Key(0x193);
    pub const KEY_FIRST: Key = Key(0x194);
    pub const KEY_LAST: Key = Key(0x195);
    pub const KEY_AB: Key = Key(0x196);
    pub const KEY_NEXT: Key = Key(0x197);
    pub const KEY_RESTART: Key = Key(0x198);
    pub const KEY_SLOW: Key = Key(0x199);
    pub const KEY_SHUFFLE: Key = Key(0x19a);
    pub const KEY_BREAK: Key = Key(0x19b);
    pub const KEY_PREVIOUS: Key = Key(0x19c);
    pub const KEY_DIGITS: Key = Key(0x19d);
    pub const KEY_TEEN: Key = Key(0x19e);
    pub const KEY_TWEN: Key = Key(0x19f);
    pub const KEY_VIDEOPHONE: Key = Key(0x1a0);
    pub const KEY_GAMES: Key = Key(0x1a1);
    pub const KEY_ZOOMIN: Key = Key(0x1a2);
    pub const KEY_ZOOMOUT: Key = Key(0x1a3);
    pub const KEY_ZOOMRESET: Key = Key(0x1a4);
    pub const KEY_WORDPROCESSOR: Key = Key(0x1a5);
    pub const KEY_EDITOR: Key = Key(0x1a6);
    pub const KEY_SPREADSHEET: Key = Key(0x1a7);
    pub const KEY_GRAPHICSEDITOR: Key = Key(0x1a8);
    pub const KEY_PRESENTATION: Key = Key(0x1a9);
    pub const KEY_DATABASE: Key = Key(0x1aa);
    pub const KEY_NEWS: Key = Key(0x1ab);
    pub const KEY_VOICEMAIL: Key = Key(0x1ac);
    pub const KEY_ADDRESSBOOK: Key = Key(0x1ad);
    pub const KEY_MESSENGER: Key = Key(0x1ae);
    pub const KEY_DISPLAYTOGGLE: Key = Key(0x1af);
    pub const KEY_SPELLCHECK: Key = Key(0x1b0);
    pub const KEY_LOGOFF: Key = Key(0x1b1);
    pub const KEY_DOLLAR: Key = Key(0x1b2);
    pub const KEY_EURO: Key = Key(0x1b3);
    pub const KEY_FRAMEBACK: Key = Key(0x1b4);
    pub const KEY_FRAMEFORWARD: Key = Key(0x1b5);
    pub const KEY_CONTEXT_MENU: Key = Key(0x1b6);
    pub const KEY_MEDIA_REPEAT: Key = Key(0x1b7);
    pub const KEY_10CHANNELSUP: Key = Key(0x1b8);
    pub const KEY_10CHANNELSDOWN: Key = Key(0x1b9);
    pub const KEY_IMAGES: Key = Key(0x1ba);
    pub const KEY_PICKUP_PHONE: Key = Key(0x1bd);
    pub const KEY_HANGUP_PHONE: Key = Key(0x1be);
    pub const KEY_DEL_EOL: Key = Key(0x1c0);
    pub const KEY_DEL_EOS: Key = Key(0x1c1);
    pub const KEY_INS_LINE: Key = Key(0x1c2);
    pub const KEY_DEL_LINE: Key = Key(0x1c3);
    pub const KEY_FN: Key = Key(0x1d0);
    pub const KEY_FN_ESC: Key = Key(0x1d1);
    pub const KEY_FN_F1: Key = Key(0x1d2);
    pub const KEY_FN_F2: Key = Key(0x1d3);
    pub const KEY_FN_F3: Key = Key(0x1d4);
    pub const KEY_FN_F4: Key = Key(0x1d5);
    pub const KEY_FN_F5: Key = Key(0x1d6);
    pub const KEY_FN_F6: Key = Key(0x1d7);
    pub const KEY_FN_F7: Key = Key(0x1d8);
    pub const KEY_FN_F8: Key = Key(0x1d9);
    pub const KEY_FN_F9: Key = Key(0x1da);
    pub const KEY_FN_F10: Key = Key(0x1db);
    pub const KEY_FN_F11: Key = Key(0x1dc);
    pub const KEY_FN_F12: Key = Key(0x1dd);
    pub const KEY_FN_1: Key = Key(0x1de);
    pub const KEY_FN_2: Key = Key(0x1df);
    pub const KEY_FN_D: Key = Key(0x1e0);
    pub const KEY_FN_E: Key = Key(0x1e1);
    pub const KEY_FN_F: Key = Key(0x1e2);
    pub const KEY_FN_S: Key = Key(0x1e3);
    pub const KEY_FN_B: Key = Key(0x1e4);
    pub const KEY_BRL_DOT1: Key = Key(0x1f1);
    pub const KEY_BRL_DOT2: Key = Key(0x1f2);
    pub const KEY_BRL_DOT3: Key = Key(0x1f3);
    pub const KEY_BRL_DOT4: Key = Key(0x1f4);
    pub const KEY_BRL_DOT5: Key = Key(0x1f5);
    pub const KEY_BRL_DOT6: Key = Key(0x1f6);
    pub const KEY_BRL_DOT7: Key = Key(0x1f7);
    pub const KEY_BRL_DOT8: Key = Key(0x1f8);
    pub const KEY_BRL_DOT9: Key = Key(0x1f9);
    pub const KEY_BRL_DOT10: Key = Key(0x1fa);
    pub const KEY_NUMERIC_0: Key = Key(0x200);
    pub const KEY_NUMERIC_1: Key = Key(0x201);
    pub const KEY_NUMERIC_2: Key = Key(0x202);
    pub const KEY_NUMERIC_3: Key = Key(0x203);
    pub const KEY_NUMERIC_4: Key = Key(0x204);
    pub const KEY_NUMERIC_5: Key = Key(0x205);
    pub const KEY_NUMERIC_6: Key = Key(0x206);
    pub const KEY_NUMERIC_7: Key = Key(0x207);
    pub const KEY_NUMERIC_8: Key = Key(0x208);
    pub const KEY_NUMERIC_9: Key = Key(0x209);
    pub const KEY_NUMERIC_STAR: Key = Key(0x20a);
    pub const KEY_NUMERIC_POUND: Key = Key(0x20b);
    pub const KEY_NUMERIC_A: Key = Key(0x20c);
    pub const KEY_NUMERIC_B: Key = Key(0x20d);
    pub const KEY_NUMERIC_C: Key = Key(0x20e);
    pub const KEY_NUMERIC_D: Key = Key(0x20f);
    pub const KEY_CAMERA_FOCUS: Key = Key(0x210);
    pub const KEY_WPS_BUTTON: Key = Key(0x211);
    pub const KEY_TOUCHPAD_TOGGLE: Key = Key(0x212);
    pub const KEY_TOUCHPAD_ON: Key = Key(0x213);
    pub const KEY_TOUCHPAD_OFF: Key = Key(0x214);
    pub const KEY_CAMERA_ZOOMIN: Key = Key(0x215);
    pub const KEY_CAMERA_ZOOMOUT: Key = Key(0x216);
    pub const KEY_CAMERA_UP: Key = Key(0x217);
    pub const KEY_CAMERA_DOWN: Key = Key(0x218);
    pub const KEY_CAMERA_LEFT: Key = Key(0x219);
    pub const KEY_CAMERA_RIGHT: Key = Key(0x21a);
    pub const KEY_ATTENDANT_ON: Key = Key(0x21b);
    pub const KEY_ATTENDANT_OFF: Key = Key(0x21c);
    pub const KEY_ATTENDANT_TOGGLE: Key = Key(0x21d);
    pub const KEY_LIGHTS_TOGGLE: Key = Key(0x21e);
    pub const KEY_ALS_TOGGLE: Key = Key(0x230);
    pub const KEY_BUTTONCONFIG: Key = Key(0x240);
    pub const KEY_TASKMANAGER: Key = Key(0x241);
    pub const KEY_JOURNAL: Key = Key(0x242);
    pub const KEY_CONTROLPANEL: Key = Key(0x243);
    pub const KEY_APPSELECT: Key = Key(0x244);
    pub const KEY_SCREENSAVER: Key = Key(0x245);
    pub const KEY_VOICECOMMAND: Key = Key(0x246);
    pub const KEY_ASSISTANT: Key = Key(0x247);
    pub const KEY_KBD_LAYOUT_NEXT: Key = Key(0x248);
    pub const KEY_BRIGHTNESS_MIN: Key = Key(0x250);
    pub const KEY_BRIGHTNESS_MAX: Key = Key(0x251);
    pub const KEY_KBDINPUTASSIST_PREV: Key = Key(0x260);
    pub const KEY_KBDINPUTASSIST_NEXT: Key = Key(0x261);
    pub const KEY_KBDINPUTASSIST_PREVGROUP: Key = Key(0x262);
    pub const KEY_KBDINPUTASSIST_NEXTGROUP: Key = Key(0x263);
    pub const KEY_KBDINPUTASSIST_ACCEPT: Key = Key(0x264);
    pub const KEY_KBDINPUTASSIST_CANCEL: Key = Key(0x265);
    pub const KEY_RIGHT_UP: Key = Key(0x266);
    pub const KEY_RIGHT_DOWN: Key = Key(0x267);
    pub const KEY_LEFT_UP: Key = Key(0x268);
    pub const KEY_LEFT_DOWN: Key = Key(0x269);
    pub const KEY_ROOT_MENU: Key = Key(0x26a);
    pub const KEY_MEDIA_TOP_MENU: Key = Key(0x26b);
    pub const KEY_NUMERIC_11: Key = Key(0x26c);
    pub const KEY_NUMERIC_12: Key = Key(0x26d);
    pub const KEY_AUDIO_DESC: Key = Key(0x26e);
    pub const KEY_3D_MODE: Key = Key(0x26f);
    pub const KEY_NEXT_FAVORITE: Key = Key(0x270);
    pub const KEY_STOP_RECORD: Key = Key(0x271);
    pub const KEY_PAUSE_RECORD: Key = Key(0x272);
    pub const KEY_VOD: Key = Key(0x273);
    pub const KEY_UNMUTE: Key = Key(0x274);
    pub const KEY_FASTREVERSE: Key = Key(0x275);
    pub const KEY_SLOWREVERSE: Key = Key(0x276);
    pub const KEY_DATA: Key = Key(0x277);
    pub const KEY_ONSCREEN_KEYBOARD: Key = Key(0x278);
    pub const KEY_PRIVACY_SCREEN_TOGGLE: Key = Key(0x279);
    pub const KEY_SELECTIVE_SCREENSHOT: Key = Key(0x27a);
}

pub(super) const NAMES: [(&str, u16); 550] = [
    ("KEY_RESERVED", 0x0),
    ("KEY_ESC", 0x1),
    ("KEY_1", 0x2),
    ("KEY_2", 0x3),
    ("KEY_3", 0x4),
    ("KEY_4", 0x5),
    ("KEY_5", 0x6),
    ("KEY_6", 0x7),
    ("KEY_7", 0x8),
    ("KEY_8", 0x9),
    ("KEY_9", 0xa),
    ("KEY_0", 0xb),
    ("KEY_MINUS", 0xc),
    ("KEY_EQUAL", 0xd),
    ("KEY_BACKSPACE", 0xe),
    ("KEY_TAB", 0xf),
    ("KEY_Q", 0x10),
    ("KEY_W", 0x11),
    ("KEY_E", 0x12),
    ("KEY_R", 0x13),
    ("KEY_T", 0x14),
    ("KEY_Y", 0x15),
    ("KEY_U", 0x16),
    ("KEY_I", 0x17),
    ("KEY_O", 0x18),
    ("KEY_P", 0x19),
    ("KEY_LEFTBRACE", 0x1a),
    ("KEY_RIGHTBRACE", 0x1b),
    ("KEY_ENTER", 0x1c),
    ("KEY_LEFTCTRL", 0x1d),
    ("KEY_A", 0x1e),
    ("KEY_S", 0x1f),
    ("KEY_D", 0x20),
    ("KEY_F", 0x21),
    ("KEY_G", 0x22),
    ("KEY_H", 0x23),
    ("KEY_J", 0x24),
    ("KEY_K", 0x25),
    ("KEY_L", 0x26),
    ("KEY_SEMICOLON", 0x27),
    ("KEY_APOSTROPHE", 0x28),
    ("KEY_GRAVE", 0x29),
    ("KEY_LEFTSHIFT", 0x2a),
    ("KEY_BACKSLASH", 0x2b),
    ("KEY_Z", 0x2c),
    ("KEY_X", 0x2d),
    ("KEY_C", 0x2e),
    ("KEY_V", 0x2f),
    ("KEY_B", 0x30),
    ("KEY_N", 0x31),
    ("KEY_M", 0x32),
    ("KEY_COMMA", 0x33),
    ("KEY_DOT", 0x34),
    ("KEY_SLASH", 0x35),
    ("KEY_RIGHTSHIFT", 0x36),
    ("KEY_KPASTERISK", 0x37),
    ("KEY_LEFTALT", 0x38),
    ("KEY_SPACE", 0x39),
    ("KEY_CAPSLOCK", 0x3a),
    ("KEY_F1", 0x3b),
    ("KEY_F2", 0x3c),
    ("KEY_F3", 0x3d),
    ("KEY_F4", 0x3e),
    ("KEY_F5", 0x3f),
    ("KEY_F6", 0x40),
    ("KEY_F7", 0x41),
    ("KEY_F8", 0x42),
    ("KEY_F9", 0x43),
    ("KEY_F10", 0x44),
    ("KEY_NUMLOCK", 0x45),
    ("KEY_SCROLLLOCK", 0x46),
    ("KEY_KP7", 0x47),
    ("KEY_KP8", 0x48),
    ("KEY_KP9", 0x49),
    ("KEY_KPMINUS", 0x4a),
    ("KEY_KP4", 0x4b),
    ("KEY_KP5", 0x4c),
    ("KEY_KP6", 0x4d),
    ("KEY_KPPLUS", 0x4e),
    ("KEY_KP1", 0x4f),
    ("KEY_KP2", 0x50),
    ("KEY_KP3", 0x51),
    ("KEY_KP0", 0x52),
    ("KEY_KPDOT", 0x53),
    ("KEY_ZENKAKUHANKAKU", 0x55),
    ("KEY_102ND", 0x56),
    ("KEY_F11", 0x57),
    ("KEY_F12", 0x58),
    ("KEY_RO", 0x59),
    ("KEY_KATAKANA", 0x5a),
    ("KEY_HIRAGANA", 0x5b),
    ("KEY_HENKAN", 0x5c),
    ("KEY_KATAKANAHIRAGANA", 0x5d),
    ("KEY_MUHENKAN", 0x5e),
    ("KEY_KPJPCOMMA", 0x5f),
    ("KEY_KPENTER", 0x60),
    ("KEY_RIGHTCTRL", 0x61),
    ("KEY_KPSLASH", 0x62),
    ("KEY_SYSRQ", 0x63),
    ("KEY_RIGHTALT", 0x64),
    ("KEY_LINEFEED", 0x65),
    ("KEY_HOME", 0x66),
    ("KEY_UP", 0x67),
    ("KEY_PAGEUP", 0x68),
    ("KEY_LEFT", 0x69),
    ("KEY_RIGHT", 0x6a),
    ("KEY_END", 0x6b),
    ("KEY_DOWN", 0x6c),
    ("KEY_PAGEDOWN", 0x6d),
    ("KEY_INSERT", 0x6e),
    ("KEY_DELETE", 0x6f),
    ("KEY_MACRO", 0x70),
    ("KEY_MUTE", 0x71),
    ("KEY_VOLUMEDOWN", 0x72),
    ("KEY_VOLUMEUP", 0x73),
    ("KEY_POWER", 0x74),
    ("KEY_KPEQUAL", 0x75),
    ("KEY_KPPLUSMINUS", 0x76),
    ("KEY_PAUSE", 0x77),
    ("KEY_SCALE", 0x78),
    ("KEY_KPCOMMA", 0x79),
    ("KEY_HANGEUL", 0x7a),
    ("KEY_HANJA", 0x7b),
    ("KEY_YEN", 0x7c),
    ("KEY_LEFTMETA", 0x7d),
    ("KEY_RIGHTMETA", 0x7e),
    ("KEY_COMPOSE", 0x7f),
    ("KEY_STOP", 0x80),
    ("KEY_AGAIN", 0x81),
    ("KEY_PROPS", 0x82),
    ("KEY_UNDO", 0x83),
    ("KEY_FRONT", 0x84),
    ("KEY_COPY", 0x85),
    ("KEY_OPEN", 0x86),
    ("KEY_PASTE", 0x87),
    ("KEY_FIND", 0x88),
    ("KEY_CUT", 0x89),
    ("KEY_HELP", 0x8a),
    ("KEY_MENU", 0x8b),
    ("KEY_CALC", 0x8c),
    ("KEY_SETUP", 0x8d),
    ("KEY_SLEEP", 0x8e),
    ("KEY_WAKEUP", 0x8f),
    ("KEY_FILE", 0x90),
    ("KEY_SENDFILE", 0x91),
    ("KEY_DELETEFILE", 0x92),
    ("KEY_XFER", 0x93),
    ("KEY_PROG1", 0x94),
    ("KEY_PROG2", 0x95),
    ("KEY_WWW", 0x96),
    ("KEY_MSDOS", 0x97),
    ("KEY_COFFEE", 0x98),
    ("KEY_DIRECTION", 0x99),
    ("KEY_ROTATE_DISPLAY", 0x99),
    ("KEY_CYCLEWINDOWS", 0x9a),
    ("KEY_MAIL", 0x9b),
    ("KEY_BOOKMARKS", 0x9c),
    ("KEY_COMPUTER", 0x9d),
    ("KEY_BACK", 0x9e),
    ("KEY_FORWARD", 0x9f),
    ("KEY_CLOSECD", 0xa0),
    ("KEY_EJECTCD", 0xa1),
    ("KEY_EJECTCLOSECD", 0xa2),
    ("KEY_NEXTSONG", 0xa3),
    ("KEY_PLAYPAUSE", 0xa4),
    ("KEY_PREVIOUSSONG", 0xa5),
    ("KEY_STOPCD", 0xa6),
    ("KEY_RECORD", 0xa7),
    ("KEY_REWIND", 0xa8),
    ("KEY_PHONE", 0xa9),
    ("KEY_ISO", 0xaa),
    ("KEY_CONFIG", 0xab),
    ("KEY_HOMEPAGE", 0xac),
    ("KEY_REFRESH", 0xad),
    ("KEY_EXIT", 0xae),
    ("KEY_MOVE", 0xaf),
    ("KEY_EDIT", 0xb0),
    ("KEY_SCROLLUP", 0xb1),
    ("KEY_SCROLLDOWN", 0xb2),
    ("KEY_KPLEFTPAREN", 0xb3),
    ("KEY_KPRIGHTPAREN", 0xb4),
    ("KEY_NEW", 0xb5),
    ("KEY_REDO", 0xb6),
    ("KEY_F13", 0xb7),
    ("KEY_F14", 0xb8),
    ("KEY_F15", 0xb9),
    ("KEY_F16", 0xba),
    ("KEY_F17", 0xbb),
    ("KEY_F18", 0xbc),
    ("KEY_F19", 0xbd),
    ("KEY_F20", 0xbe),
    ("KEY_F21", 0xbf),
    ("KEY_F22", 0xc0),
    ("KEY_F23", 0xc1),
    ("KEY_F24", 0xc2),
    ("KEY_PLAYCD", 0xc8),
    ("KEY_PAUSECD", 0xc9),
    ("KEY_PROG3", 0xca),
    ("KEY_PROG4", 0xcb),
    ("KEY_DASHBOARD", 0xcc),
    ("KEY_SUSPEND", 0xcd),
    ("KEY_CLOSE", 0xce),
    ("KEY_PLAY", 0xcf),
    ("KEY_FASTFORWARD", 0xd0),
    ("KEY_BASSBOOST", 0xd1),
    ("KEY_PRINT", 0xd2),
    ("KEY_HP", 0xd3),
    ("KEY_CAMERA", 0xd4),
    ("KEY_SOUND", 0xd5),
    ("KEY_QUESTION", 0xd6),
    ("KEY_EMAIL", 0xd7),
    ("KEY_CHAT", 0xd8),
    ("KEY_SEARCH", 0xd9),
    ("KEY_CONNECT", 0xda),
    ("KEY_FINANCE", 0xdb),
    ("KEY_SPORT", 0xdc),
    ("KEY_SHOP", 0xdd),
    ("KEY_ALTERASE", 0xde),
    ("KEY_CANCEL", 0xdf),
    ("KEY_BRIGHTNESSDOWN", 0xe0),
    ("KEY_BRIGHTNESSUP", 0xe1),
    ("KEY_MEDIA", 0xe2),
    ("KEY_SWITCHVIDEOMODE", 0xe3),
    ("KEY_KBDILLUMTOGGLE", 0xe4),
    ("KEY_KBDILLUMDOWN", 0xe5),
    ("KEY_KBDILLUMUP", 0xe6),
    ("KEY_SEND", 0xe7),
    ("KEY_REPLY", 0xe8),
    ("KEY_FORWARDMAIL", 0xe9),
    ("KEY_SAVE", 0xea),
    ("KEY_DOCUMENTS", 0xeb),
    ("KEY_BATTERY", 0xec),
    ("KEY_BLUETOOTH", 0xed),
    ("KEY_WLAN", 0xee),
    ("KEY_UWB", 0xef),
    ("KEY_UNKNOWN", 0xf0),
    ("KEY_VIDEO_NEXT", 0xf1),
    ("KEY_VIDEO_PREV", 0xf2),
    ("KEY_BRIGHTNESS_CYCLE", 0xf3),
    ("KEY_BRIGHTNESS_AUTO", 0xf4),
    ("KEY_DISPLAY_OFF", 0xf5),
    ("KEY_WWAN", 0xf6),
    ("KEY_RFKILL", 0xf7),
    ("KEY_MICMUTE", 0xf8),
    ("BTN_0", 0x100),
    ("BTN_1", 0x101),
    ("BTN_2", 0x102),
    ("BTN_3", 0x103),
    ("BTN_4", 0x104),
    ("BTN_5", 0x105),
    ("BTN_6", 0x106),
    ("BTN_7", 0x107),
    ("BTN_8", 0x108),
    ("BTN_9", 0x109),
    ("BTN_LEFT", 0x110),
    ("BTN_RIGHT", 0x111),
    ("BTN_MIDDLE", 0x112),
    ("BTN_SIDE", 0x113),
    ("BTN_EXTRA", 0x114),
    ("BTN_FORWARD", 0x115),
    ("BTN_BACK", 0x116),
    ("BTN_TASK", 0x117),
    ("BTN_TRIGGER", 0x120),
    ("BTN_THUMB", 0x121),
    ("BTN_THUMB2", 0x122),
    ("BTN_TOP", 0x123),
    ("BTN_TOP2", 0x124),
    ("BTN_PINKIE", 0x125),
    ("BTN_BASE", 0x126),
    ("BTN_BASE2", 0x127),
    ("BTN_BASE3", 0x128),
    ("BTN_BASE4", 0x129),
    ("BTN_BASE5", 0x12a),
    ("BTN_BASE6", 0x12b),
    ("BTN_DEAD", 0x12f),
    ("BTN_SOUTH", 0x130),
    ("BTN_EAST", 0x131),
    ("BTN_C", 0x132),
    ("BTN_NORTH", 0x133),
    ("BTN_WEST", 0x134),
    ("BTN_Z", 0x135),
    ("BTN_TL", 0x136),
    ("BTN_TR", 0x137),
    ("BTN_TL2", 0x138),
    ("BTN_TR2", 0x139),
    ("BTN_SELECT", 0x13a),
    ("BTN_START", 0x13b),
    ("BTN_MODE", 0x13c),
    ("BTN_THUMBL", 0x13d),
    ("BTN_THUMBR", 0x13e),
    ("BTN_TOOL_PEN", 0x140),
    ("BTN_TOOL_RUBBER", 0x141),
    ("BTN_TOOL_BRUSH", 0x142),
    ("BTN_TOOL_PENCIL", 0x143),
    ("BTN_TOOL_AIRBRUSH", 0x144),
    ("BTN_TOOL_FINGER", 0x145),
    ("BTN_TOOL_MOUSE", 0x146),
    ("BTN_TOOL_LENS", 0x147),
    ("BTN_TOOL_QUINTTAP", 0x148),
    ("BTN_TOUCH", 0x14a),
    ("BTN_STYLUS", 0x14b),
    ("BTN_STYLUS2", 0x14c),
    ("BTN_TOOL_DOUBLETAP", 0x14d),
    ("BTN_TOOL_TRIPLETAP", 0x14e),
    ("BTN_TOOL_QUADTAP", 0x14f),
    ("BTN_GEAR_DOWN", 0x150),
    ("BTN_GEAR_UP", 0x151),
    ("KEY_OK", 0x160),
    ("KEY_SELECT", 0x161),
    ("KEY_GOTO", 0x162),
    ("KEY_CLEAR", 0x163),
    ("KEY_POWER2", 0x164),
    ("KEY_OPTION", 0x165),
    ("KEY_INFO", 0x166),
    ("KEY_TIME", 0x167),
    ("KEY_VENDOR", 0x168),
    ("KEY_ARCHIVE", 0x169),
    ("KEY_PROGRAM", 0x16a),
    ("KEY_CHANNEL", 0x16b),
    ("KEY_FAVORITES", 0x16c),
    ("KEY_EPG", 0x16d),
    ("KEY_PVR", 0x16e),
    ("KEY_MHP", 0x16f),
    ("KEY_LANGUAGE", 0x170),
    ("KEY_TITLE", 0x171),
    ("KEY_SUBTITLE", 0x172),
    ("KEY_ANGLE", 0x173),
    ("KEY_ZOOM", 0x174),
    ("KEY_FULL_SCREEN", 0x174),
    ("KEY_MODE", 0x175),
    ("KEY_KEYBOARD", 0x176),
    ("KEY_SCREEN", 0x177),
    ("KEY_PC", 0x178),
    ("KEY_TV", 0x179),
    ("KEY_TV2", 0x17a),
    ("KEY_VCR", 0x17b),
    ("KEY_VCR2", 0x17c),
    ("KEY_SAT", 0x17d),
    ("KEY_SAT2", 0x17e),
    ("KEY_CD", 0x17f),
    ("KEY_TAPE", 0x180),
    ("KEY_RADIO", 0x181),
    ("KEY_TUNER", 0x182),
    ("KEY_PLAYER", 0x183),
    ("KEY_TEXT", 0x184),
    ("KEY_DVD", 0x185),
    ("KEY_AUX", 0x186),
    ("KEY_MP3", 0x187),
    ("KEY_AUDIO", 0x188),
    ("KEY_VIDEO", 0x189),
    ("KEY_DIRECTORY", 0x18a),
    ("KEY_LIST", 0x18b),
    ("KEY_MEMO", 0x18c),
    ("KEY_CALENDAR", 0x18d),
    ("KEY_RED", 0x18e),
    ("KEY_GREEN", 0x18f),
    ("KEY_YELLOW", 0x190),
    ("KEY_BLUE", 0x191),
    ("KEY_CHANNELUP", 0x192),
    ("KEY_CHANNELDOWN", 0x193),
    ("KEY_FIRST", 0x194),
    ("KEY_LAST", 0x195),
    ("KEY_AB", 0x196),
    ("KEY_NEXT", 0x197),
    ("KEY_RESTART", 0x198),
    ("KEY_SLOW", 0x199),
    ("KEY_SHUFFLE", 0x19a),
    ("KEY_BREAK", 0x19b),
    ("KEY_PREVIOUS", 0x19c),
    ("KEY_DIGITS", 0x19d),
    ("KEY_TEEN", 0x19e),
    ("KEY_TWEN", 0x19f),
    ("KEY_VIDEOPHONE", 0x1a0),
    ("KEY_GAMES", 0x1a1),
    ("KEY_ZOOMIN", 0x1a2),
    ("KEY_ZOOMOUT", 0x1a3),
    ("KEY_ZOOMRESET", 0x1a4),
    ("KEY_WORDPROCESSOR", 0x1a5),
    ("KEY_EDITOR", 0x1a6),
    ("KEY_SPREADSHEET", 0x1a7),
    ("KEY_GRAPHICSEDITOR", 0x1a8),
    ("KEY_PRESENTATION", 0x1a9),
    ("KEY_DATABASE", 0x1aa),
    ("KEY_NEWS", 0x1ab),
    ("KEY_VOICEMAIL", 0x1ac),
    ("KEY_ADDRESSBOOK", 0x1ad),
    ("KEY_MESSENGER", 0x1ae),
    ("KEY_DISPLAYTOGGLE", 0x1af),
    ("KEY_SPELLCHECK", 0x1b0),
    ("KEY_LOGOFF", 0x1b1),
    ("KEY_DOLLAR", 0x1b2),
    ("KEY_EURO", 0x1b3),
    ("KEY_FRAMEBACK", 0x1b4),
    ("KEY_FRAMEFORWARD", 0x1b5),
    ("KEY_CONTEXT_MENU", 0x1b6),
    ("KEY_MEDIA_REPEAT", 0x1b7),
    ("KEY_10CHANNELSUP", 0x1b8),
    ("KEY_10CHANNELSDOWN", 0x1b9),
    ("KEY_IMAGES", 0x1ba),
    ("KEY_PICKUP_PHONE", 0x1bd),
    ("KEY_HANGUP_PHONE", 0x1be),
    ("KEY_DEL_EOL", 0x1c0),
    ("KEY_DEL_EOS", 0x1c1),
    ("KEY_INS_LINE", 0x1c2),
    ("KEY_DEL_LINE", 0x1c3),
    ("KEY_FN", 0x1d0),
    ("KEY_FN_ESC", 0x1d1),
    ("KEY_FN_F1", 0x1d2),
    ("KEY_FN_F2", 0x1d3),
    ("KEY_FN_F3", 0x1d4),
    ("KEY_FN_F4", 0x1d5),
    ("KEY_FN_F5", 0x1d6),
    ("KEY_FN_F6", 0x1d7),
    ("KEY_FN_F7", 0x1d8),
    ("KEY_FN_F8", 0x1d9),
    ("KEY_FN_F9", 0x1da),
    ("KEY_FN_F10", 0x1db),
    ("KEY_FN_F11", 0x1dc),
    ("KEY_FN_F12", 0x1dd),
    ("KEY_FN_1", 0x1de),
    ("KEY_FN_2", 0x1df),
    ("KEY_FN_D", 0x1e0),
    ("KEY_FN_E", 0x1e1),
    ("KEY_FN_F", 0x1e2),
    ("KEY_FN_S", 0x1e3),
    ("KEY_FN_B", 0x1e4),
    ("KEY_BRL_DOT1", 0x1f1),
    ("KEY_BRL_DOT2", 0x1f2),
    ("KEY_BRL_DOT3", 0x1f3),
    ("KEY_BRL_DOT4", 0x1f4),
    ("KEY_BRL_DOT5", 0x1f5),
    ("KEY_BRL_DOT6", 0x1f6),
    ("KEY_BRL_DOT7", 0x1f7),
    ("KEY_BRL_DOT8", 0x1f8),
    ("KEY_BRL_DOT9", 0x1f9),
    ("KEY_BRL_DOT10", 0x1fa),
    ("KEY_NUMERIC_0", 0x200),
    ("KEY_NUMERIC_1", 0x201),
    ("KEY_NUMERIC_2", 0x202),
    ("KEY_NUMERIC_3", 0x203),
    ("KEY_NUMERIC_4", 0x204),
    ("KEY_NUMERIC_5", 0x205),
    ("KEY_NUMERIC_6", 0x206),
    ("KEY_NUMERIC_7", 0x207),
    ("KEY_NUMERIC_8", 0x208),
    ("KEY_NUMERIC_9", 0x209),
    ("KEY_NUMERIC_STAR", 0x20a),
    ("KEY_NUMERIC_POUND", 0x20b),
    ("KEY_NUMERIC_A", 0x20c),
    ("KEY_NUMERIC_B", 0x20d),
    ("KEY_NUMERIC_C", 0x20e),
    ("KEY_NUMERIC_D", 0x20f),
    ("KEY_CAMERA_FOCUS", 0x210),
    ("KEY_WPS_BUTTON", 0x211),
    ("KEY_TOUCHPAD_TOGGLE", 0x212),
    ("KEY_TOUCHPAD_ON", 0x213),
    ("KEY_TOUCHPAD_OFF", 0x214),
    ("KEY_CAMERA_ZOOMIN", 0x215),
    ("KEY_CAMERA_ZOOMOUT", 0x216),
    ("KEY_CAMERA_UP", 0x217),
    ("KEY_CAMERA_DOWN", 0x218),
    ("KEY_CAMERA_LEFT", 0x219),
    ("KEY_CAMERA_RIGHT", 0x21a),
    ("KEY_ATTENDANT_ON", 0x21b),
    ("KEY_ATTENDANT_OFF", 0x21c),
    ("KEY_ATTENDANT_TOGGLE", 0x21d),
    ("KEY_LIGHTS_TOGGLE", 0x21e),
    ("BTN_DPAD_UP", 0x220),
    ("BTN_DPAD_DOWN", 0x221),
    ("BTN_DPAD_LEFT", 0x222),
    ("BTN_DPAD_RIGHT", 0x223),
    ("KEY_ALS_TOGGLE", 0x230),
    ("KEY_BUTTONCONFIG", 0x240),
    ("KEY_TASKMANAGER", 0x241),
    ("KEY_JOURNAL", 0x242),
    ("KEY_CONTROLPANEL", 0x243),
    ("KEY_APPSELECT", 0x244),
    ("KEY_SCREENSAVER", 0x245),
    ("KEY_VOICECOMMAND", 0x246),
    ("KEY_ASSISTANT", 0x247),
    ("KEY_KBD_LAYOUT_NEXT", 0x248),
    ("KEY_BRIGHTNESS_MIN", 0x250),
    ("KEY_BRIGHTNESS_MAX", 0x251),
    ("KEY_KBDINPUTASSIST_PREV", 0x260),
    ("KEY_KBDINPUTASSIST_NEXT", 0x261),
    ("KEY_KBDINPUTASSIST_PREVGROUP", 0x262),
    ("KEY_KBDINPUTASSIST_NEXTGROUP", 0x263),
    ("KEY_KBDINPUTASSIST_ACCEPT", 0x264),
    ("KEY_KBDINPUTASSIST_CANCEL", 0x265),
    ("KEY_RIGHT_UP", 0x266),
    ("KEY_RIGHT_DOWN", 0x267),
    ("KEY_LEFT_UP", 0x268),
    ("KEY_LEFT_DOWN", 0x269),
    ("KEY_ROOT_MENU", 0x26a),
    ("KEY_MEDIA_TOP_MENU", 0x26b),
    ("KEY_NUMERIC_11", 0x26c),
    ("KEY_NUMERIC_12", 0x26d),
    ("KEY_AUDIO_DESC", 0x26e),
    ("KEY_3D_MODE", 0x26f),
    ("KEY_NEXT_FAVORITE", 0x270),
    ("KEY_STOP_RECORD", 0x271),
    ("KEY_PAUSE_RECORD", 0x272),
    ("KEY_VOD", 0x273),
    ("KEY_UNMUTE", 0x274),
    ("KEY_FASTREVERSE", 0x275),
    ("KEY_SLOWREVERSE", 0x276),
    ("KEY_DATA", 0x277),
    ("KEY_ONSCREEN_KEYBOARD", 0x278),
    ("KEY_PRIVACY_SCREEN_TOGGLE", 0x279),
    ("KEY_SELECTIVE_SCREENSHOT", 0x27a),
    ("BTN_TRIGGER_HAPPY1", 0x2c0),
    ("BTN_TRIGGER_HAPPY2", 0x2c1),
    ("BTN_TRIGGER_HAPPY3", 0x2c2),
    ("BTN_TRIGGER_HAPPY4", 0x2c3),
    ("BTN_TRIGGER_HAPPY5", 0x2c4),
    ("BTN_TRIGGER_HAPPY6", 0x2c5),
    ("BTN_TRIGGER_HAPPY7", 0x2c6),
    ("BTN_TRIGGER_HAPPY8", 0x2c7),
    ("BTN_TRIGGER_HAPPY9", 0x2c8),
    ("BTN_TRIGGER_HAPPY10", 0x2c9),
    ("BTN_TRIGGER_HAPPY11", 0x2ca),
    ("BTN_TRIGGER_HAPPY12", 0x2cb),
    ("BTN_TRIGGER_HAPPY13", 0x2cc),
    ("BTN_TRIGGER_HAPPY14", 0x2cd),
    ("BTN_TRIGGER_HAPPY15", 0x2ce),
    ("BTN_TRIGGER_HAPPY16", 0x2cf),
    ("BTN_TRIGGER_HAPPY17", 0x2d0),
    ("BTN_TRIGGER_HAPPY18", 0x2d1),
    ("BTN_TRIGGER_HAPPY19", 0x2d2),
    ("BTN_TRIGGER_HAPPY20", 0x2d3),
    ("BTN_TRIGGER_HAPPY21", 0x2d4),
    ("BTN_TRIGGER_HAPPY22", 0x2d5),
    ("BTN_TRIGGER_HAPPY23", 0x2d6),
    ("BTN_TRIGGER_HAPPY24", 0x2d7),
    ("BTN_TRIGGER_HAPPY25", 0x2d8),
    ("BTN_TRIGGER_HAPPY26", 0x2d9),
    ("BTN_TRIGGER_HAPPY27", 0x2da),
    ("BTN_TRIGGER_HAPPY28", 0x2db),
    ("BTN_TRIGGER_HAPPY29", 0x2dc),
    ("BTN_TRIGGER_HAPPY30", 0x2dd),
    ("BTN_TRIGGER_HAPPY31", 0x2de),
    ("BTN_TRIGGER_HAPPY32", 0x2df),
    ("BTN_TRIGGER_HAPPY33", 0x2e0),
    ("BTN_TRIGGER_HAPPY34", 0x2e1),
    ("BTN_TRIGGER_HAPPY35", 0x2e2),
    ("BTN_TRIGGER_HAPPY36", 0x2e3),
    ("BTN_TRIGGER_HAPPY37", 0x2e4),
    ("BTN_TRIGGER_HAPPY38", 0x2e5),
    ("BTN_TRIGGER_HAPPY39", 0x2e6),
    ("BTN_TRIGGER_HAPPY40", 0x2e7),
];
