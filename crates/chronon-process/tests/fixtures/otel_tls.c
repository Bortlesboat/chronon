_Thread_local const void *otel_thread_ctx_v1;

void set_context(const void *record) {
    otel_thread_ctx_v1 = record;
}
