// Send the same WM_DELETE_WINDOW as a window manager's close button.
// The graphical test runs Xvfb without a window manager. Never destroy the
// window directly, since doing so bypasses the application's exit handling.
#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <stdio.h>
#include <stdlib.h>

int main(int argc, char **argv) {
    if (argc != 3 || argv[1][0] != ':') return 2;
    Display *d = XOpenDisplay(argv[1]);
    if (!d) return 2;
    const unsigned long pid = strtoul(argv[2], NULL, 10);
    Window root, parent, *children = NULL;
    unsigned int count = 0;
    if (!pid || !XQueryTree(d, DefaultRootWindow(d), &root, &parent, &children, &count)) return 2;
    Atom pid_atom = XInternAtom(d, "_NET_WM_PID", False);
    Atom close = XInternAtom(d, "WM_DELETE_WINDOW", False);
    int sent = 0;
    for (unsigned int i = 0; i < count && !sent; ++i) {
        Window w = children[i];
        Atom type;
        int format;
        unsigned long n, bytes;
        unsigned char *data = NULL;
        if (XGetWindowProperty(d, w, pid_atom, 0, 1, False, XA_CARDINAL,
                               &type, &format, &n, &bytes, &data) != Success) continue;
        int ours = type == XA_CARDINAL && format == 32 && n == 1 && *(unsigned long *)data == pid;
        if (data) XFree(data);
        if (!ours) continue;
        Atom *protocols = NULL;
        int length = 0;
        if (!XGetWMProtocols(d, w, &protocols, &length)) continue;
        for (int j = 0; j < length; ++j) {
            if (protocols[j] != close) continue;
            XEvent event = {0};
            event.xclient.type = ClientMessage;
            event.xclient.window = w;
            event.xclient.message_type = XInternAtom(d, "WM_PROTOCOLS", False);
            event.xclient.format = 32;
            event.xclient.data.l[0] = close;
            event.xclient.data.l[1] = CurrentTime;
            sent = XSendEvent(d, w, False, NoEventMask, &event);
            break;
        }
        XFree(protocols);
    }
    XFree(children);
    XCloseDisplay(d);
    if (!sent) fprintf(stderr, "No closable window for test process %lu\n", pid);
    return sent ? 0 : 1;
}
