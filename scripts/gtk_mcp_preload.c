#define _GNU_SOURCE

#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <pwd.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef void (*gtk_mcp_attach_fn)(void *app);
typedef int (*orig_g_application_run_fn)(void *application, int argc, char **argv);
typedef void (*orig_gtk_window_present_fn)(void *window);
typedef void *(*gtk_window_get_app_fn)(void *window);
typedef unsigned long (*gtk_app_get_type_fn)(void);
typedef int (*g_type_is_a_fn)(void *instance, unsigned long iface_type);

static pthread_mutex_t g_mcp_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_mcp_loaded = 0;
static gtk_mcp_attach_fn g_mcp_attach = NULL;

static void *dlopen_capi_candidate(const char *dir) {
    if (dir == NULL || dir[0] == '\0') {
        return NULL;
    }
    char path[PATH_MAX];
    int n = snprintf(path, sizeof(path), "%s/.local/lib/libgtk_mcp_agent_capi.so", dir);
    if (n < 0 || (size_t)n >= sizeof(path)) {
        return NULL;
    }
    return dlopen(path, RTLD_NOW | RTLD_GLOBAL);
}

static void init_gtk_mcp_locked(void) {
    if (g_mcp_loaded) {
        return;
    }
    g_mcp_loaded = 1;

    void *handle = NULL;
    const char *explicit_lib = getenv("GTK_MCP_CAPI_LIB");
    if (explicit_lib != NULL && explicit_lib[0] != '\0') {
        handle = dlopen(explicit_lib, RTLD_NOW | RTLD_GLOBAL);
    }
    if (handle == NULL) {
        handle = dlopen_capi_candidate(getenv("HOME"));
    }
    if (handle == NULL) {
        struct passwd *pw = getpwuid(getuid());
        if (pw != NULL) {
            handle = dlopen_capi_candidate(pw->pw_dir);
        }
    }
    if (handle == NULL) {
        return;
    }

    void *sym = dlsym(handle, "gtk_mcp_agent_attach");
    if (sym != NULL) {
        memcpy(&g_mcp_attach, &sym, sizeof(g_mcp_attach));
    }
}

static void maybe_attach_app(void *app) {
    if (app == NULL) {
        return;
    }

    gtk_mcp_attach_fn attach_fn = NULL;
    pthread_mutex_lock(&g_mcp_mu);
    init_gtk_mcp_locked();
    attach_fn = g_mcp_attach;
    pthread_mutex_unlock(&g_mcp_mu);

    if (attach_fn == NULL) {
        return;
    }

    void *sym_get_type = dlsym(RTLD_DEFAULT, "gtk_application_get_type");
    void *sym_is_a = dlsym(RTLD_DEFAULT, "g_type_check_instance_is_a");
    if (sym_get_type != NULL && sym_is_a != NULL) {
        gtk_app_get_type_fn get_type_fn = NULL;
        g_type_is_a_fn is_a_fn = NULL;
        memcpy(&get_type_fn, &sym_get_type, sizeof(get_type_fn));
        memcpy(&is_a_fn, &sym_is_a, sizeof(is_a_fn));
        if (!is_a_fn(app, get_type_fn())) {
            return;
        }
    }

    attach_fn(app);
}

int g_application_run(void *application, int argc, char **argv) {
    orig_g_application_run_fn real_run = NULL;
    void *sym = dlsym(RTLD_NEXT, "g_application_run");
    if (sym == NULL) {
        fprintf(stderr, "gtk_mcp_preload: failed to resolve g_application_run\n");
        return 1;
    }
    memcpy(&real_run, &sym, sizeof(real_run));

    maybe_attach_app(application);
    return real_run(application, argc, argv);
}

void gtk_window_present(void *window) {
    orig_gtk_window_present_fn real_present = NULL;
    void *sym = dlsym(RTLD_NEXT, "gtk_window_present");
    if (sym == NULL) {
        fprintf(stderr, "gtk_mcp_preload: failed to resolve gtk_window_present\n");
        return;
    }
    memcpy(&real_present, &sym, sizeof(real_present));

    if (window != NULL) {
        void *sym_get_app = dlsym(RTLD_DEFAULT, "gtk_window_get_application");
        if (sym_get_app != NULL) {
            gtk_window_get_app_fn get_app_fn = NULL;
            memcpy(&get_app_fn, &sym_get_app, sizeof(get_app_fn));
            maybe_attach_app(get_app_fn(window));
        }
    }

    real_present(window);
}
