//! Tests of the text of `main.conf`.

use super::{Conf, Refusal, Setting, TakenBack, check_every_promise};

/// The sections and the commented keys of the file of `BlueZ` 5.82, in its order, `Client`
/// below `[CSIS]` among them; the explanations are left out.
const BLUEZ_5_82: &str = "[General]\n\n# The name of the adapter\n#Name = BlueZ\n\n\
    # Off for a machine that is a peripheral only\n#ReverseServiceDiscovery = true\n\n\
    #NameResolving = true\n#Experimental = false\n#Testing = false\n\n\
    [BR]\n# Classic Bluetooth\n#LinkSupervisionTimeout=\n#PageTimeout=\n\n\
    [LE]\n#CentralAddressResolution = 1\n\n# Connections\n#MinConnectionInterval=\n\
    #MaxConnectionInterval=\n#ConnectionLatency=\n#ConnectionSupervisionTimeout=\n\
    #Autoconnecttimeout=\n\n#EnableAdvMonInterleaveScan=\n\n\
    [GATT]\n#Cache = always\n#Channels = 1\n\n[CSIS]\n#Rank = 0\n#Client = true\n\n\
    [AVDTP]\n#SessionMode = basic\n\n[AVRCP]\n#VolumeWithoutTarget = false\n\n\
    [Policy]\n#ReconnectIntervals=1,2,4,8,16,32,64\n#AutoEnable=true\n\n\
    [AdvMon]\n#RSSISamplingPeriod=0xFF\n";

/// The same of 5.66 (Debian 12): no `[CSIS]`, no `[AVRCP]`, fewer keys.
const BLUEZ_5_66: &str = "[General]\n\n#Name = BlueZ\n\n#ReverseServiceDiscovery = true\n\n\
    #NameResolving = true\n#Experimental = false\n\n\
    [BR]\n#LinkSupervisionTimeout=\n\n\
    [LE]\n#MinConnectionInterval=\n#MaxConnectionInterval=\n#ConnectionLatency=\n\
    #ConnectionSupervisionTimeout=\n#Autoconnecttimeout=\n\n\
    [GATT]\n#Cache = always\n#Channels = 3\n\n[AVDTP]\n#SessionMode = basic\n\n\
    [Policy]\n#AutoEnable=true\n\n[AdvMon]\n#RSSISamplingPeriod=0xFF\n";

const ADDED_REVERSE: &str = "# Added by `matter-rs bluetooth setup`: ReverseServiceDiscovery\nReverseServiceDiscovery = false\n";
const ADDED_TIMEOUT: &str = "# Added by `matter-rs bluetooth setup`: ConnectionSupervisionTimeout\nConnectionSupervisionTimeout = 400\n";

fn text(conf: &Conf) -> String {
    String::from_utf8(conf.to_bytes()).expect("text")
}

/// What `setup` makes of a file; `undo` has to give the file back.
fn set_up(before: &str) -> String {
    check_every_promise(before.as_bytes());
    let mut conf = Conf::parse(before.as_bytes());
    conf.set_up().expect("a file that can be set up");
    let after = text(&conf);
    conf.undo();
    assert_eq!(text(&conf), before);
    after
}

fn undo(before: &str) -> (String, Vec<TakenBack>) {
    let mut conf = Conf::parse(before.as_bytes());
    let taken = conf.undo();
    (text(&conf), taken)
}

#[test]
fn the_files_of_bluez_get_two_lines_for_each_key_and_nothing_else() {
    for file in [BLUEZ_5_82, BLUEZ_5_66] {
        let expected = file
            .replace(
                "#ReverseServiceDiscovery = true\n",
                &format!("#ReverseServiceDiscovery = true\n{ADDED_REVERSE}"),
            )
            .replace(
                "#ConnectionSupervisionTimeout=\n",
                &format!("#ConnectionSupervisionTimeout=\n{ADDED_TIMEOUT}"),
            );
        let after = set_up(file);
        assert_eq!(after, expected);
        let general = after.find("\nReverseServiceDiscovery").unwrap();
        let timeout = after.find("\nConnectionSupervisionTimeout").unwrap();
        assert!(general < after.find("[BR]").unwrap());
        assert!(after.find("[LE]").unwrap() < timeout && timeout < after.find("[GATT]").unwrap());
    }
}

#[test]
fn a_value_of_the_user_is_changed_and_comes_back_as_it_was() {
    let before =
        "[General]\n  ReverseServiceDiscovery=true  \n[LE]\nConnectionSupervisionTimeout = 0x64\n";
    let conf = Conf::parse(before.as_bytes());
    assert_eq!(
        conf.value(Setting::SupervisionTimeout).as_deref(),
        Some("0x64")
    );
    let after = set_up(before);
    assert_eq!(
        after,
        "[General]\n# Changed by `matter-rs bluetooth setup`, before:   ReverseServiceDiscovery=true  \n\
         ReverseServiceDiscovery = false\n[LE]\n\
         # Changed by `matter-rs bluetooth setup`, before: ConnectionSupervisionTimeout = 0x64\n\
         ConnectionSupervisionTimeout = 400\n"
    );
    assert_eq!(
        undo(&after).1,
        [
            TakenBack::Restored(Setting::ReverseDiscovery, String::from("true")),
            TakenBack::Restored(Setting::SupervisionTimeout, String::from("0x64")),
        ]
    );
}

/// Whoever followed the guide by hand has nothing to change, however the values are written,
/// and `undo` leaves the lines alone.
#[test]
fn settings_made_by_hand_are_in_place_and_not_ours() {
    for (reverse, timeout) in [("false", "400"), ("0", "0x190"), ("false", "0620")] {
        let file = format!(
            "[General]\nReverseServiceDiscovery={reverse}\n[LE]\nConnectionSupervisionTimeout={timeout}\n"
        );
        assert_eq!(set_up(&file), file);
        assert_eq!(undo(&file), (file.clone(), Vec::new()));
        let conf = Conf::parse(file.as_bytes());
        for setting in Setting::ALL {
            assert!(conf.is_met(setting) && !conf.is_ours(setting));
        }
    }
    // BlueZ forgives a space behind a word and not behind a number.
    let spaces =
        "[General]\nReverseServiceDiscovery = false \n[LE]\nConnectionSupervisionTimeout = 400 \n";
    let mut conf = Conf::parse(spaces.as_bytes());
    assert_eq!(conf.set_up(), Ok(vec![Setting::SupervisionTimeout]));
    set_up(spaces);
}

#[test]
fn a_missing_section_is_added_at_the_end_and_goes_again() {
    assert_eq!(
        set_up("[General]\nName = a\n[Policy]\n"),
        format!(
            "[General]\n{ADDED_REVERSE}Name = a\n[Policy]\n\
             # Section added by `matter-rs bluetooth setup`\n[LE]\n{ADDED_TIMEOUT}"
        )
    );
    for empty in ["", "\n", "# only a comment\n", "# no line end"] {
        set_up(empty);
    }
}

#[test]
fn a_key_in_the_wrong_section_is_left_there_and_named() {
    let before =
        "[General]\nConnectionSupervisionTimeout = 400\n[LE]\nReverseServiceDiscovery = false\n";
    let after = set_up(before);
    assert_eq!(
        after,
        format!(
            "[General]\n{ADDED_REVERSE}ConnectionSupervisionTimeout = 400\n\
             [LE]\n{ADDED_TIMEOUT}ReverseServiceDiscovery = false\n"
        )
    );
    assert_eq!(
        Conf::parse(before.as_bytes()).misplaced(),
        [
            (2, Setting::SupervisionTimeout, String::from("General")),
            (4, Setting::ReverseDiscovery, String::from("LE")),
        ]
    );
}

/// The last of several counts for `BlueZ`, also where the section is there twice.
#[test]
fn of_a_key_that_is_there_twice_the_one_that_counts_is_changed() {
    let before = "[General]\nReverseServiceDiscovery = false\n[LE]\nConnectionSupervisionTimeout = 400\n\
                  [General]\nReverseServiceDiscovery = true\n";
    assert_eq!(
        set_up(before),
        "[General]\nReverseServiceDiscovery = false\n[LE]\nConnectionSupervisionTimeout = 400\n\
         [General]\n# Changed by `matter-rs bluetooth setup`, before: ReverseServiceDiscovery = true\n\
         ReverseServiceDiscovery = false\n"
    );
}

#[test]
fn line_ends_and_a_missing_one_at_the_end_stay() {
    let windows = BLUEZ_5_82.replace('\n', "\r\n");
    let after = set_up(&windows);
    assert_eq!(after.matches('\n').count(), after.matches("\r\n").count());
    assert_eq!(
        after.matches('\n').count(),
        windows.matches('\n').count() + 4
    );

    for before in [
        "[General]\n[LE]",
        "[General]\r\n[LE]",
        "[LE]\n[General]\nReverseServiceDiscovery = true",
        "[LE]\n[General]\n#ReverseServiceDiscovery = true",
        "[General]",
        "[Policy]\nAutoEnable = true",
    ] {
        assert!(!set_up(before).ends_with('\n'), "{before:?}");
    }
}

#[test]
fn undo_leaves_what_somebody_else_changed() {
    let after = set_up(BLUEZ_5_82);
    // Another key, another section, a line above.
    let changed = format!(
        "# by hand\n{}[Extra]\nKey = 1\n",
        after.replace("#Name = BlueZ", "Name = Hall")
    );
    let expected = format!(
        "# by hand\n{}[Extra]\nKey = 1\n",
        BLUEZ_5_82.replace("#Name = BlueZ", "Name = Hall")
    );
    assert_eq!(undo(&changed).0, expected);

    // One of our own lines: theirs stays, the other of ours goes.
    let changed = after.replace("Timeout = 400", "Timeout = 600");
    let (result, taken) = undo(&changed);
    assert_eq!(
        result,
        BLUEZ_5_82.replace(
            "#ConnectionSupervisionTimeout=\n",
            "#ConnectionSupervisionTimeout=\nConnectionSupervisionTimeout = 600\n"
        )
    );
    assert_eq!(
        taken,
        [
            TakenBack::Removed(Setting::ReverseDiscovery),
            TakenBack::ChangedSince(Setting::SupervisionTimeout),
        ]
    );

    // Our line taken out, the comment left.
    let changed = after.replace("\nReverseServiceDiscovery = false", "");
    assert_eq!(undo(&changed).0, BLUEZ_5_82);

    // A key put into a section we added keeps the section.
    let added = set_up("[General]\n");
    let (result, _) = undo(&format!("{added}ConnectionLatency = 1\n"));
    assert_eq!(result, "[General]\n[LE]\nConnectionLatency = 1\n");
    let (result, _) = undo(&format!("{added}\n[GATT]\nCache = no\n"));
    assert_eq!(result, "[General]\n\n[GATT]\nCache = no\n");
}

/// An upgrade of `bluez` can bring a new file. Nothing in it is ours, and `undo` brings
/// nothing of the old one back.
#[test]
fn undo_leaves_a_file_that_was_replaced_alone() {
    let old = BLUEZ_5_66.replace("#ReverseS", "ReverseS");
    assert!(set_up(&old).contains("before: ReverseServiceDiscovery = true"));
    assert_eq!(undo(BLUEZ_5_82), (BLUEZ_5_82.to_owned(), Vec::new()));
    assert!(!Conf::parse(BLUEZ_5_82.as_bytes()).has_marks());
}

/// Set up, changed by hand, set up again: `undo` gives what the hand wrote.
#[test]
fn a_second_setup_takes_the_users_new_value_for_the_earlier_one() {
    let changed = set_up(BLUEZ_5_82).replace("Timeout = 400", "Timeout = 600");
    let mut conf = Conf::parse(changed.as_bytes());
    assert_eq!(conf.set_up(), Ok(vec![Setting::SupervisionTimeout]));
    assert_eq!(text(&conf).matches("matter-rs bluetooth setup").count(), 2);
    conf.undo();
    assert_eq!(
        conf.value(Setting::SupervisionTimeout).as_deref(),
        Some("600")
    );
    assert_eq!(conf.value(Setting::ReverseDiscovery), None);
}

#[test]
fn a_file_bluez_cannot_read_is_refused() {
    for (file, line) in [
        ("[General]\nName\n", 2),
        ("Name = a\n[General]\n", 1),
        ("[General]\n[LE\n", 2),
        ("[General] # x\n", 1),
        ("[]\n", 1),
        ("[General]\n= 1\n", 2),
        ("[General]\n\n; x\n", 3),
        ("[General]\nName[a = 1\n", 2),
        ("\u{feff}[General]\n", 1),
    ] {
        check_every_promise(file.as_bytes());
        let refused = Conf::parse(file.as_bytes()).set_up();
        assert_eq!(refused, Err(Refusal::Unreadable(line)), "{file:?}");
    }
    assert_eq!(
        Conf::parse(b"[General]\n\0\0\0").set_up(),
        Err(Refusal::NotText)
    );
}

/// 2 x (1 + latency) x interval x 1.25 ms has to be below 4 s.
#[test]
fn an_interval_that_does_not_go_with_four_seconds_is_refused() {
    let with = |interval: &str, latency: &str| {
        let file =
            format!("[LE]\nMaxConnectionInterval = {interval}\nConnectionLatency = {latency}\n");
        check_every_promise(file.as_bytes());
        Conf::parse(file.as_bytes()).set_up()
    };
    assert!(with("40", "0").is_ok());
    assert!(with("1599", "0").is_ok());
    assert_eq!(
        with("1600", "0"),
        Err(Refusal::Interval {
            interval: 1600,
            latency: 0
        })
    );
    assert!(with("40", "38").is_ok());
    assert!(with("40", "39").is_err());
    // BlueZ leaves these out: too long, no number, not given.
    assert!(with("3201", "0").is_ok());
    assert!(with("long", "500").is_ok());
    assert!(with("", "39").is_err());
}

/// Every file of up to four of these lines, with both line ends and without the last one.
#[test]
fn every_small_file_is_set_up_and_given_back() {
    const LINES: [&str; 11] = [
        "[General]",
        "[LE]",
        "[GATT]",
        "",
        "# c",
        "#ReverseServiceDiscovery = true",
        "ReverseServiceDiscovery=true",
        "ReverseServiceDiscovery=false",
        "ConnectionSupervisionTimeout=42",
        "ConnectionSupervisionTimeout=400",
        "no key",
    ];
    for count in 0..=4_u32 {
        for number in 0..LINES.len().pow(count) {
            let mut rest = number;
            let lines: Vec<&str> = (0..count)
                .map(|_| {
                    let line = LINES[rest % LINES.len()];
                    rest /= LINES.len();
                    line
                })
                .collect();
            for end in ["\n", "\r\n"] {
                let file = lines.join(end);
                check_every_promise(file.as_bytes());
                check_every_promise(format!("{file}{end}").as_bytes());
            }
        }
    }
}

/// The same with our own comments in the file, whole and torn apart.
#[test]
fn remains_of_our_own_comments_do_no_harm() {
    const LINES: [&str; 10] = [
        "[General]",
        "[LE]",
        "# Added by `matter-rs bluetooth setup`: ReverseServiceDiscovery",
        "# Changed by `matter-rs bluetooth setup`, before: ReverseServiceDiscovery = true",
        "# Changed by `matter-rs bluetooth setup`, before: [General]",
        "# Section added by `matter-rs bluetooth setup`",
        "# File made by `matter-rs bluetooth setup`",
        "ReverseServiceDiscovery = false",
        "ReverseServiceDiscovery = true",
        "",
    ];
    for number in 0..LINES.len().pow(4) {
        let mut rest = number;
        let mut file = String::new();
        for _ in 0..4 {
            file.push_str(LINES[rest % LINES.len()]);
            file.push('\n');
            rest /= LINES.len();
        }
        check_every_promise(file.as_bytes());
    }
}
