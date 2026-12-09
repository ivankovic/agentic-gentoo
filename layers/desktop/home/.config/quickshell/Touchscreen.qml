pragma Singleton

import QtQuick
import Quickshell
import Quickshell.Io

// The touchscreen on or off, through niri: its config includes this file (optional, so a machine
// that never toggled has none), which holds `input { touch { off } }` while it is off. Written,
// then niri told to reload, so it applies at once and survives a restart of niri or the machine.
Singleton {
    id: root

    readonly property string file: `${Quickshell.env("HOME")}/.local/state/deck/niri-touch.kdl`
    readonly property bool enabled: !/^\s*off\s*$/m.test(state.text())
    // Whether the machine has a touchscreen at all; the panel shows the toggle only then.
    property bool present: false

    function setEnabled(on) {
        writer.command = ["sh", "-c",
            'mkdir -p "${1%/*}" && printf "%s\\n" "$2" > "$1" && niri msg action load-config-file',
            "sh", file, on ? "// Touchscreen on (the omni panel writes this file)."
                : "// Touchscreen off (the omni panel writes this file).\ninput {\n    touch {\n        off\n    }\n}"];
        writer.running = true;
    }

    FileView {
        id: state
        path: root.file
        watchChanges: true
        printErrors: false
        onFileChanged: reload()
    }

    Process {
        id: writer
        onExited: state.reload()
    }

    Process {
        running: true
        command: ["sh", "-c", "udevadm info --export-db | grep -q '^E: ID_INPUT_TOUCHSCREEN=1$'"]
        onExited: code => root.present = code === 0
    }
}
