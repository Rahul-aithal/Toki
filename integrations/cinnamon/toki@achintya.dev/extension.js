// Tells toki-daemon which window has focus. Under Wayland only the compositor knows, and
// Cinnamon has no interface of its own for asking.
//
// `Changed` carries nothing: the daemon answers it by calling `GetActive`, so window titles
// are not broadcast on the session bus.

const Gio = imports.gi.Gio;
const Meta = imports.gi.Meta;

const BUS_NAME = 'dev.achintya.toki.Cinnamon';
const OBJECT_PATH = '/dev/achintya/toki/Cinnamon';
const IFACE = `
<node>
  <interface name="dev.achintya.toki.Cinnamon">
    <method name="GetActive">
      <arg type="u" direction="out" name="pid"/>
      <arg type="s" direction="out" name="id"/>
      <arg type="s" direction="out" name="app_id"/>
      <arg type="s" direction="out" name="title"/>
    </method>
    <signal name="Changed"/>
  </interface>
</node>`;

class FocusReporter {
    constructor() {
        this._window = null;
        this._titleId = 0;
        this._impl = Gio.DBusExportedObject.wrapJSObject(IFACE, this);
        this._impl.export(Gio.DBus.session, OBJECT_PATH);
        this._focusId = global.display.connect('notify::focus-window', () => this._follow());
        this._follow();
        // Last, so the daemon never finds the name before there is something to answer it.
        this._nameId = Gio.bus_own_name_on_connection(
            Gio.DBus.session, BUS_NAME, Gio.BusNameOwnerFlags.NONE, null, null);
    }

    // Track the focused window's title, and only that window's.
    _follow() {
        this._unfollow();
        this._window = global.display.focus_window;
        if (this._window)
            this._titleId = this._window.connect('notify::title', () => this._changed());
        this._changed();
    }

    _unfollow() {
        if (this._window && this._titleId)
            this._window.disconnect(this._titleId);
        this._window = null;
        this._titleId = 0;
    }

    _changed() {
        this._impl.emit_signal('Changed', null);
    }

    // A pid of 0 means nothing a person would call a window: no focus, or the desktop.
    GetActive() {
        const w = this._window;
        if (!w || w.get_window_type() === Meta.WindowType.DESKTOP)
            return [0, '', '', ''];
        return [
            Math.max(w.get_pid(), 0),
            String(w.get_id()),
            w.get_wm_class() || w.get_gtk_application_id() || '',
            w.get_title() || '',
        ];
    }

    destroy() {
        Gio.bus_unown_name(this._nameId);
        global.display.disconnect(this._focusId);
        this._unfollow();
        this._impl.unexport();
    }
}

let reporter = null;

function init() {}

function enable() {
    reporter = new FocusReporter();
}

function disable() {
    if (reporter)
        reporter.destroy();
    reporter = null;
}
