// Standalone libkrun 1.x smoke test. Only share the temporary fixtures.
#include <Hypervisor/Hypervisor.h>
#include <libkrun.h>
#include <stdio.h>

#define CHECK(call) do { int rc = (call); if (rc < 0) { \
    fprintf(stderr, "%s returned %d\n", #call, rc); return 1; } } while (0)

int main(int argc, char **argv) {
    hv_return_t rc = hv_vm_create(NULL);
    if (rc != HV_SUCCESS) {
        fprintf(stderr, "hv_vm_create: %#x\n", rc);
        return 1;
    }
    if (hv_vm_destroy() != HV_SUCCESS) return 1;
    fprintf(stderr, "Hypervisor.framework OK\n");
    CHECK(krun_set_log_level(2));
    int ctx = krun_create_ctx();
    CHECK(ctx);
    CHECK(krun_set_vm_config(ctx, 1, 512));
    CHECK(krun_disable_implicit_vsock(ctx));
    if (argc == 2) {
        CHECK(krun_add_vsock(ctx, 0));
        CHECK(krun_add_vsock_port(ctx, 1024, argv[1]));
    }
    CHECK(krun_add_virtiofs3(ctx, "/dev/root", "root", 0, true));
    CHECK(krun_add_virtiofs3(ctx, "ws0", "input", 0, true));
    CHECK(krun_add_virtiofs3(ctx, "capos-ctl", "control", 0, false));
    CHECK(krun_set_workdir(ctx, "/"));
    const char *empty[] = {NULL};
    CHECK(krun_set_exec(ctx, "/probe", empty, empty));
    CHECK(krun_start_enter(ctx));
    return 1;
}
