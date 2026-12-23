#define _GNU_SOURCE

#include <dlfcn.h>
#include <limits.h>
#include <pthread.h>
#include <pwd.h>
#include <stdio.h>
#include <stdlib.h>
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

static void *dlopen_capi_from_passwd(void) {
    long suggested = sysconf(_SC_GETPW_R_SIZE_MAX);
    size_t cap = (suggested > 16384) ? (size_t)suggested : 16384;
    char *str_buf = malloc(cap);
    if (str_buf == NULL) {
        return NULL;
    }
    struct passwd pwd_buf;
    struct passwd *pw_res = NULL;
    void *handle = NULL;
    if (getpwuid_r(getuid(), &pwd_buf, str_buf, cap, &pw_res) == 0 && pw_res != NULL) {
        handle = dlopen_capi_candidate(pw_res->pw_dir);
    }
    free(str_buf);
    return handle;
}

static void *dlopen_capi_handle(void) {
    const char *explicit_lib = getenv("GTK_MCP_CAPI_LIB");
    if (explicit_lib != NULL && explicit_lib[0] != '\0') {
        void *handle = dlopen(explicit_lib, RTLD_NOW | RTLD_GLOBAL);
        if (handle != NULL) {
            return handle;
        }
    }
    void *handle = dlopen_capi_candidate(getenv("HOME"));
    if (handle != NULL) {
        return handle;
    }
    return dlopen_capi_from_passwd();
}

static void init_gtk_mcp_locked(void) {
    if (g_mcp_loaded) {
        return;
    }
    g_mcp_loaded = 1;

    void *handle = dlopen_capi_handle();
    if (handle == NULL) {
        return;
    }

    void *sym = dlsym(handle, "gtk_mcp_agent_attach");
    if (sym != NULL) {
        union {
            void *obj;
            gtk_mcp_attach_fn fn;
        } conv = { sym };
        g_mcp_attach = conv.fn;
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
        union {
            void *obj;
            gtk_app_get_type_fn fn;
        } get_type_conv = { sym_get_type };
        union {
            void *obj;
            g_type_is_a_fn fn;
        } is_a_conv = { sym_is_a };
        if (!is_a_conv.fn(app, get_type_conv.fn())) {
            return;
        }
    }

    attach_fn(app);
}

int g_application_run(void *application, int argc, char **argv) {
    void *sym = dlsym(RTLD_NEXT, "g_application_run");
    if (sym == NULL) {
        fprintf(stderr, "gtk_mcp_preload: failed to resolve g_application_run\n");
        return 1;
    }
    union {
        void *obj;
        orig_g_application_run_fn fn;
    } run_conv = { sym };
    orig_g_application_run_fn real_run = run_conv.fn;

    maybe_attach_app(application);
    return real_run(application, argc, argv);
}

void gtk_window_present(void *window) {
    void *sym = dlsym(RTLD_NEXT, "gtk_window_present");
    if (sym == NULL) {
        fprintf(stderr, "gtk_mcp_preload: failed to resolve gtk_window_present\n");
        return;
    }
    union {
        void *obj;
        orig_gtk_window_present_fn fn;
    } present_conv = { sym };
    orig_gtk_window_present_fn real_present = present_conv.fn;

    if (window != NULL) {
        void *sym_get_app = dlsym(RTLD_DEFAULT, "gtk_window_get_application");
        if (sym_get_app != NULL) {
            union {
                void *obj;
                gtk_window_get_app_fn fn;
            } get_app_conv = { sym_get_app };
            maybe_attach_app(get_app_conv.fn(window));
        }
    }

    real_present(window);
}
