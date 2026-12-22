/* switch_loadable_module_get_codecs_sorted from switch_loadable_module.c, over the list
   switch_core_media_prepare_codecs splits from a codec string. Every name looked up answers one
   video implementation, which matches whatever qualifiers the entry carries. */
//@ define src/include/switch_types.h SWITCH_MAX_CODECS
//@ define src/include/switch_types.h MAX_FMTP_LEN
//@ define src/include/switch_utils.h switch_set_string
//@ define src/include/switch_utils.h switch_str_nil
#define SWITCH_CODEC_TYPE_VIDEO 1
#define switch_mutex_lock(mutex) ((void) 0)
#define switch_mutex_unlock(mutex) ((void) 0)
#define UNPROTECT_INTERFACE(codec) ((void) 0)
#define switch_loadable_module_sort_codecs(array, arraylen) ((void) 0)

typedef struct switch_codec_implementation {
	const char *iananame;
	int ianacode;
	int codec_type;
	int microseconds_per_packet;
	uint32_t samples_per_second;
	uint32_t actual_samples_per_second;
	int bits_per_second;
	uint32_t number_of_channels;
	struct switch_codec_implementation *next;
} switch_codec_implementation_t;
typedef struct switch_codec_interface {
	switch_codec_implementation_t *implementations;
} switch_codec_interface_t;

/* The contract of apr_cpystrn, which the switch's calls: at most size - 1 bytes and a NUL. */
static char *switch_copy_string(char *dst, const char *src, switch_size_t dst_size)
{
	snprintf(dst, dst_size, "%s", src);
	return dst;
}

/* The built-in table switch_load_core_config installs, with no <default-ptimes> configured. */
static uint32_t switch_default_ptime(const char *name, uint32_t number)
{
	(void) number;
	return !strcasecmp(name, "ilbc") || !strcasecmp(name, "isac") || !strcasecmp(name, "G723") ? 30 : 20;
}

static switch_codec_interface_t *switch_loadable_module_get_codec_interface(const char *name, const char *modname)
{
	static switch_codec_implementation_t video = { "VP8", 0, SWITCH_CODEC_TYPE_VIDEO };
	static switch_codec_interface_t found = { &video };

	oracle_record(ORACLE_CODEC, name, modname);
	return &found;
}

//@ function src/switch_core.c switch_default_rate
//@ function src/switch_loadable_module.c switch_parse_codec_buf
//@ function src/switch_loadable_module.c switch_loadable_module_get_codecs_sorted

typedef struct switch_core_media_params {
	int num_codecs;
} switch_core_media_params_t;
typedef struct switch_media_handle {
	switch_core_media_params_t *mparams;
	char *codec_order[SWITCH_MAX_CODECS];
	int codec_order_last;
	const switch_codec_implementation_t *codecs[SWITCH_MAX_CODECS];
	char fmtp[SWITCH_MAX_CODECS][MAX_FMTP_LEN];
} switch_media_handle_t;

//@ export oracle_codec_lookups (input: *const c_char, emit: Emit, ctx: *mut c_void)
void oracle_codec_lookups(const char *codec_string, oracle_emit_fn emit, void *ctx)
{
	switch_core_media_params_t mparams = { 0 };
	switch_media_handle_t handle = { &mparams };
	switch_media_handle_t *smh = &handle;
	char *tmp_codec_string = strdup(codec_string);
	int x;

	oracle_begin(emit, ctx);
	//@ block src/switch_core_media.c switch_core_media_prepare_codecs smh->codec_order_last = switch_separate_string(tmp_codec_string, ',', smh->codec_order, SWITCH_MAX_CODECS);
	//@ block src/switch_core_media.c switch_core_media_prepare_codecs smh->mparams->num_codecs = switch_loadable_module_get_codecs_sorted(smh->codecs, smh->fmtp, SWITCH_MAX_CODECS, smh->codec_order, smh->codec_order_last);
	for (x = 0; x < mparams.num_codecs; x++) {
		oracle_record(ORACLE_CODEC_FMTP, smh->fmtp[x], NULL);
	}
	free(tmp_codec_string);
}
