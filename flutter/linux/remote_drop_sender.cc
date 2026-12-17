#include "remote_drop_sender.h"

#include <cairo.h>
#include <dlfcn.h>
#include <gtk/gtk.h>
#include <cstring>
#include <string>
#include <vector>

#ifdef GDK_WINDOWING_X11
#include <gdk/gdkx.h>
#endif

namespace {

constexpr gint kPillWidth = 316;
constexpr gint kPillHeight = 46;
constexpr gint kPillMargin = 24;
constexpr guint kPollIntervalMs = 100;

struct RemoteDropSenderState {
  FlMethodChannel* channel = nullptr;
  GtkWidget* window = nullptr;
  GtkWidget* container = nullptr;
  GtkWidget* label = nullptr;
  GtkCssProvider* css_provider = nullptr;
  guint timer_id = 0;
  bool enabled = false;
  bool visible = false;
  bool hovering = false;
  int release_ticks = 0;
  std::string label_text = "Drop files here to send to controller";
};

RemoteDropSenderState g_state;

#ifdef GDK_WINDOWING_X11
using XInternAtomFn = Atom (*)(Display*, const char*, Bool);
using XGetSelectionOwnerFn = Window (*)(Display*, Atom);

struct X11DndApi {
  bool loaded = false;
  XInternAtomFn intern_atom = nullptr;
  XGetSelectionOwnerFn get_selection_owner = nullptr;
  Atom xdnd_selection = None;
};

X11DndApi g_x11_api;

bool is_x11_display(GdkDisplay* display) {
  return display != nullptr && GDK_IS_X11_DISPLAY(display);
}

bool is_x11_drag_active(GdkDisplay* display) {
  if (!is_x11_display(display)) {
    return false;
  }
  if (!g_x11_api.loaded) {
    g_x11_api.loaded = true;
    void* handle = RTLD_DEFAULT;
    g_x11_api.intern_atom =
        reinterpret_cast<XInternAtomFn>(dlsym(handle, "XInternAtom"));
    g_x11_api.get_selection_owner = reinterpret_cast<XGetSelectionOwnerFn>(
        dlsym(handle, "XGetSelectionOwner"));
    if (g_x11_api.intern_atom == nullptr ||
        g_x11_api.get_selection_owner == nullptr) {
      void* x11_lib = dlopen("libX11.so.6", RTLD_LAZY | RTLD_NOLOAD);
      if (x11_lib != nullptr) {
        g_x11_api.intern_atom =
            reinterpret_cast<XInternAtomFn>(dlsym(x11_lib, "XInternAtom"));
        g_x11_api.get_selection_owner = reinterpret_cast<XGetSelectionOwnerFn>(
            dlsym(x11_lib, "XGetSelectionOwner"));
      }
    }
  }
  if (g_x11_api.intern_atom == nullptr ||
      g_x11_api.get_selection_owner == nullptr) {
    return false;
  }
  Display* xdpy = gdk_x11_display_get_xdisplay(display);
  if (xdpy == nullptr) {
    return false;
  }
  if (g_x11_api.xdnd_selection == None) {
    g_x11_api.xdnd_selection =
        g_x11_api.intern_atom(xdpy, "XdndSelection", False);
  }
  if (g_x11_api.xdnd_selection == None) {
    return false;
  }
  return g_x11_api.get_selection_owner(xdpy, g_x11_api.xdnd_selection) != None;
}
#else
bool is_x11_display(GdkDisplay*) { return false; }
bool is_x11_drag_active(GdkDisplay*) { return false; }
#endif

void set_pill_hovered(bool hovered) {
  g_state.hovering = hovered;
  if (g_state.container == nullptr) {
    return;
  }
  GtkStyleContext* ctx = gtk_widget_get_style_context(g_state.container);
  if (hovered) {
    gtk_style_context_add_class(ctx, "hovered");
  } else {
    gtk_style_context_remove_class(ctx, "hovered");
  }
}

void hide_pill() {
  set_pill_hovered(false);
  if (g_state.window != nullptr && g_state.visible) {
    gtk_widget_hide(g_state.window);
  }
  g_state.visible = false;
  g_state.release_ticks = 0;
}

gboolean on_pill_draw(GtkWidget*, cairo_t* cr, gpointer) {
  cairo_save(cr);
  cairo_set_operator(cr, CAIRO_OPERATOR_SOURCE);
  cairo_set_source_rgba(cr, 0.0, 0.0, 0.0, 0.0);
  cairo_paint(cr);
  cairo_restore(cr);
  return FALSE;
}

gboolean on_drag_motion(GtkWidget*,
                        GdkDragContext*,
                        gint,
                        gint,
                        guint,
                        gpointer) {
  set_pill_hovered(true);
  // Return FALSE so GTK_DEST_DEFAULT_MOTION validates text/uri-list and sets drag status.
  return FALSE;
}

void on_drag_leave(GtkWidget*, GdkDragContext*, guint, gpointer) {
  set_pill_hovered(false);
}

void on_drag_data_received(GtkWidget*,
                           GdkDragContext*,
                           gint,
                           gint,
                           GtkSelectionData* selection_data,
                           guint,
                           guint,
                           gpointer) {
  set_pill_hovered(false);
  gchar** uris = gtk_selection_data_get_uris(selection_data);
  std::vector<std::string> paths;
  if (uris != nullptr) {
    for (int i = 0; uris[i] != nullptr; ++i) {
      gchar* filename = g_filename_from_uri(uris[i], nullptr, nullptr);
      if (filename != nullptr) {
        if (filename[0] != '\0') {
          paths.emplace_back(filename);
        }
        g_free(filename);
      }
    }
    g_strfreev(uris);
  }

  GdkDisplay* display = gdk_display_get_default();
  if (is_x11_display(display)) {
    hide_pill();
  }

  if (!paths.empty() && g_state.channel != nullptr) {
    g_autoptr(FlValue) args = fl_value_new_list();
    for (const auto& path : paths) {
      fl_value_append_take(args, fl_value_new_string(path.c_str()));
    }
    fl_method_channel_invoke_method(g_state.channel, "onFilesDropped", args,
                                    nullptr, nullptr, nullptr);
  }
}

void ensure_pill_window() {
  if (g_state.window != nullptr) {
    return;
  }
  GtkWidget* window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
  gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
  gtk_window_set_resizable(GTK_WINDOW(window), FALSE);
  gtk_window_set_keep_above(GTK_WINDOW(window), TRUE);
  gtk_window_set_skip_taskbar_hint(GTK_WINDOW(window), TRUE);
  gtk_window_set_skip_pager_hint(GTK_WINDOW(window), TRUE);
  gtk_window_set_accept_focus(GTK_WINDOW(window), FALSE);
  gtk_window_set_type_hint(GTK_WINDOW(window), GDK_WINDOW_TYPE_HINT_UTILITY);
  gtk_widget_set_size_request(window, kPillWidth, kPillHeight);
  gtk_widget_set_app_paintable(window, TRUE);

  GdkScreen* screen = gtk_widget_get_screen(window);
  if (screen != nullptr) {
    GdkVisual* visual = gdk_screen_get_rgba_visual(screen);
    if (visual != nullptr) {
      gtk_widget_set_visual(window, visual);
    }
  }
  g_signal_connect(window, "draw", G_CALLBACK(on_pill_draw), nullptr);

  GtkWidget* box = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
  gtk_widget_set_name(box, "rustdesk-drop-pill");
  gtk_widget_set_halign(box, GTK_ALIGN_FILL);
  gtk_widget_set_valign(box, GTK_ALIGN_FILL);
  gtk_widget_set_hexpand(box, TRUE);
  gtk_widget_set_vexpand(box, TRUE);

  GtkWidget* inner = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
  gtk_widget_set_halign(inner, GTK_ALIGN_CENTER);
  gtk_widget_set_valign(inner, GTK_ALIGN_CENTER);
  gtk_widget_set_hexpand(inner, TRUE);
  gtk_widget_set_vexpand(inner, TRUE);

  GtkWidget* icon = gtk_label_new("\xe2\x86\x97");
  gtk_widget_set_name(icon, "rustdesk-drop-pill-icon");

  GtkWidget* label = gtk_label_new(g_state.label_text.c_str());
  gtk_widget_set_name(label, "rustdesk-drop-pill-label");
  gtk_label_set_ellipsize(GTK_LABEL(label), PANGO_ELLIPSIZE_END);
  gtk_label_set_single_line_mode(GTK_LABEL(label), TRUE);

  gtk_box_pack_start(GTK_BOX(inner), icon, FALSE, FALSE, 0);
  gtk_box_pack_start(GTK_BOX(inner), label, FALSE, FALSE, 0);
  gtk_container_add(GTK_CONTAINER(box), inner);
  gtk_container_add(GTK_CONTAINER(window), box);

  GtkCssProvider* css = gtk_css_provider_new();
  const char* kPillCss =
      "#rustdesk-drop-pill {"
      "  background-color: rgba(252, 253, 255, 0.96);"
      "  border: 2px solid rgba(47, 124, 246, 0.85);"
      "  border-radius: 23px;"
      "  padding: 0 18px;"
      "}"
      "#rustdesk-drop-pill.hovered {"
      "  background-color: rgba(238, 246, 255, 0.98);"
      "  border: 2.5px solid #1c6cf0;"
      "}"
      "#rustdesk-drop-pill-icon {"
      "  color: #2f7cf6;"
      "  font-size: 15px;"
      "  font-weight: 600;"
      "}"
      "#rustdesk-drop-pill-label {"
      "  color: #1f2329;"
      "  font-size: 13px;"
      "  font-weight: 500;"
      "}";
  gtk_css_provider_load_from_data(css, kPillCss, -1, nullptr);
  if (screen != nullptr) {
    gtk_style_context_add_provider_for_screen(
        screen, GTK_STYLE_PROVIDER(css),
        GTK_STYLE_PROVIDER_PRIORITY_APPLICATION);
  }

  static GtkTargetEntry kTargets[] = {
      {const_cast<gchar*>("text/uri-list"), 0, 0},
  };
  gtk_drag_dest_set(
      window,
      static_cast<GtkDestDefaults>(GTK_DEST_DEFAULT_MOTION | GTK_DEST_DEFAULT_DROP),
      kTargets, 1, GDK_ACTION_COPY);
  g_signal_connect(window, "drag-motion", G_CALLBACK(on_drag_motion), nullptr);
  g_signal_connect(window, "drag-leave", G_CALLBACK(on_drag_leave), nullptr);
  g_signal_connect(window, "drag-data-received",
                   G_CALLBACK(on_drag_data_received), nullptr);

  g_state.window = window;
  g_state.container = box;
  g_state.label = label;
  g_state.css_provider = css;
}

void show_pill_bottom_right(gint pointer_x, gint pointer_y) {
  ensure_pill_window();
  if (g_state.label != nullptr) {
    gtk_label_set_text(GTK_LABEL(g_state.label), g_state.label_text.c_str());
  }
  GdkDisplay* display = gdk_display_get_default();
  GdkRectangle workarea = {0, 0, 1280, 720};
  if (display != nullptr) {
#if GTK_CHECK_VERSION(3, 22, 0)
    GdkMonitor* monitor =
        gdk_display_get_monitor_at_point(display, pointer_x, pointer_y);
    if (monitor == nullptr) {
      monitor = gdk_display_get_primary_monitor(display);
    }
    if (monitor == nullptr && gdk_display_get_n_monitors(display) > 0) {
      monitor = gdk_display_get_monitor(display, 0);
    }
    if (monitor != nullptr) {
      gdk_monitor_get_workarea(monitor, &workarea);
    }
#else
    GdkScreen* screen = gdk_display_get_default_screen(display);
    if (screen != nullptr) {
      gint mon = gdk_screen_get_monitor_at_point(screen, pointer_x, pointer_y);
      gdk_screen_get_monitor_workarea(screen, mon, &workarea);
    }
#endif
  }

  gint x = workarea.x + workarea.width - kPillWidth - kPillMargin;
  gint y = workarea.y + workarea.height - kPillHeight - kPillMargin;
  gtk_window_move(GTK_WINDOW(g_state.window), x, y);
  gtk_widget_show_all(g_state.window);
  gtk_window_move(GTK_WINDOW(g_state.window), x, y);
  gtk_window_set_keep_above(GTK_WINDOW(g_state.window), TRUE);
  g_state.visible = true;
}

gboolean poll_x11_drag_state(gpointer) {
  if (!g_state.enabled) {
    g_state.timer_id = 0;
    return G_SOURCE_REMOVE;
  }
  GdkDisplay* display = gdk_display_get_default();
  if (!is_x11_display(display)) {
    return G_SOURCE_CONTINUE;
  }

  gint cur_x = 0;
  gint cur_y = 0;
  GdkModifierType mask = static_cast<GdkModifierType>(0);
#if GTK_CHECK_VERSION(3, 20, 0)
  GdkSeat* seat = gdk_display_get_default_seat(display);
  GdkDevice* pointer = seat != nullptr ? gdk_seat_get_pointer(seat) : nullptr;
#else
  GdkDeviceManager* devman = gdk_display_get_device_manager(display);
  GdkDevice* pointer =
      devman != nullptr ? gdk_device_manager_get_client_pointer(devman)
                        : nullptr;
#endif
  GdkWindow* root = gdk_get_default_root_window();
  if (pointer != nullptr && root != nullptr) {
    gdk_window_get_device_position(root, pointer, &cur_x, &cur_y, &mask);
  }

  bool button_down =
      (mask & (GDK_BUTTON1_MASK | GDK_BUTTON2_MASK | GDK_BUTTON3_MASK)) != 0;
  bool drag_active = is_x11_drag_active(display);

  if (button_down && drag_active) {
    g_state.release_ticks = 0;
    if (!g_state.visible) {
      show_pill_bottom_right(cur_x, cur_y);
    }
  } else if (!button_down && g_state.visible) {
    g_state.release_ticks += 1;
    if ((!g_state.hovering && g_state.release_ticks >= 3) ||
        g_state.release_ticks >= 6) {
      hide_pill();
    }
  }
  return G_SOURCE_CONTINUE;
}

void apply_enabled(bool enable) {
  g_state.enabled = enable;
  GdkDisplay* display = gdk_display_get_default();
  if (enable) {
    if (is_x11_display(display)) {
      if (g_state.timer_id == 0) {
        g_state.timer_id =
            g_timeout_add(kPollIntervalMs, poll_x11_drag_state, nullptr);
      }
    } else {
      // Wayland prevents background clients from polling global pointer/drag
      // state; keep the compact pill available while a remote session is active.
      show_pill_bottom_right(0, 0);
    }
  } else {
    if (g_state.timer_id != 0) {
      g_source_remove(g_state.timer_id);
      g_state.timer_id = 0;
    }
    hide_pill();
  }
}

void on_method_call(FlMethodChannel*,
                    FlMethodCall* method_call,
                    gpointer) {
  const gchar* method = fl_method_call_get_name(method_call);
  if (std::strcmp(method, "setEnabled") == 0) {
    FlValue* args = fl_method_call_get_args(method_call);
    bool enable = false;
    if (args != nullptr && fl_value_get_type(args) == FL_VALUE_TYPE_MAP) {
      FlValue* enabled_val = fl_value_lookup_string(args, "enabled");
      if (enabled_val != nullptr &&
          fl_value_get_type(enabled_val) == FL_VALUE_TYPE_BOOL) {
        enable = fl_value_get_bool(enabled_val);
      }
      FlValue* label_val = fl_value_lookup_string(args, "label");
      if (label_val != nullptr &&
          fl_value_get_type(label_val) == FL_VALUE_TYPE_STRING) {
        const gchar* txt = fl_value_get_string(label_val);
        if (txt != nullptr && txt[0] != '\0') {
          g_state.label_text = txt;
          if (g_state.label != nullptr) {
            gtk_label_set_text(GTK_LABEL(g_state.label), txt);
          }
        }
      }
    }
    apply_enabled(enable);
    g_autoptr(FlValue) result = fl_value_new_bool(TRUE);
    fl_method_call_respond_success(method_call, result, nullptr);
  } else {
    fl_method_call_respond_not_implemented(method_call, nullptr);
  }
}

}  // namespace

void remote_drop_sender_init(FlEngine* engine) {
  if (engine == nullptr) {
    return;
  }
  remote_drop_sender_dispose();
  g_autoptr(FlStandardMethodCodec) codec = fl_standard_method_codec_new();
  g_state.channel = fl_method_channel_new(
      fl_engine_get_binary_messenger(engine), "remote_drop_sender",
      FL_METHOD_CODEC(codec));
  fl_method_channel_set_method_call_handler(g_state.channel, on_method_call,
                                            nullptr, nullptr);
}

void remote_drop_sender_dispose() {
  apply_enabled(false);
  if (g_state.window != nullptr) {
    gtk_widget_destroy(g_state.window);
    g_state.window = nullptr;
    g_state.container = nullptr;
    g_state.label = nullptr;
  }
  if (g_state.css_provider != nullptr) {
    GdkScreen* screen = gdk_screen_get_default();
    if (screen != nullptr) {
      gtk_style_context_remove_provider_for_screen(
          screen, GTK_STYLE_PROVIDER(g_state.css_provider));
    }
    g_clear_object(&g_state.css_provider);
  }
  g_clear_object(&g_state.channel);
}
