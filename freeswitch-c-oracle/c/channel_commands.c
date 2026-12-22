/* The commands that read a channel or conference name and a value off their API argument line. */
//@ define src/mod/applications/mod_commands/mod_commands.c GETVAR_SYNTAX
//@ define src/mod/applications/mod_commands/mod_commands.c SETVAR_SYNTAX
//@ define src/mod/applications/mod_commands/mod_commands.c UUID_DEFLECT_SYNTAX
#define SWITCH_MESSAGE_INDICATE_DEFLECT 0

typedef struct switch_core_session_message {
	const char *from;
	int message_id;
	const char *string_arg;
	const char *string_reply;
} switch_core_session_message_t;

static switch_core_session_t *switch_core_session_locate(const char *uuid)
{
	oracle_field("uuid", uuid);
	return &oracle_session;
}

static void switch_channel_add_variable_var_check(switch_channel_t *channel, const char *name, const char *value,
												  switch_bool_t var_check, int stack)
{
	(void) channel;
	(void) var_check;
	(void) stack;
	oracle_field("name", name);
	oracle_field("value", value);
}

static void switch_core_session_receive_message(switch_core_session_t *session, const switch_core_session_message_t *message)
{
	(void) session;
	oracle_field("uri", message->string_arg);
}

//@ function src/mod/applications/mod_commands/mod_commands.c uuid_getvar_function
//@ function src/mod/applications/mod_commands/mod_commands.c uuid_setvar_function
//@ function src/mod/applications/mod_commands/mod_commands.c uuid_deflect

static void oracle_api_command(switch_status_t (*api)(const char *, switch_core_session_t *, switch_stream_handle_t *),
							   const char *arg, oracle_emit_fn emit, void *ctx)
{
	switch_stream_handle_t stream = { 0 };
	char *stripped;

	oracle_begin(emit, ctx);
	stream.write_function = oracle_stream_write;
	stripped = switch_strip_whitespace(arg);
	api(stripped, NULL, &stream);
	free(stripped);
	oracle_session_release();
}

/* Each on its argument line after switch_api_execute strips it: FIELD for the channel it looks up
   and what it hands on, LOOKUP for a variable it reads. */
//@ export oracle_uuid_getvar (input: *const c_char, emit: Emit, ctx: *mut c_void)
void oracle_uuid_getvar(const char *arg, oracle_emit_fn emit, void *ctx)
{
	oracle_api_command(uuid_getvar_function, arg, emit, ctx);
}

//@ export oracle_uuid_setvar (input: *const c_char, emit: Emit, ctx: *mut c_void)
void oracle_uuid_setvar(const char *arg, oracle_emit_fn emit, void *ctx)
{
	oracle_api_command(uuid_setvar_function, arg, emit, ctx);
}

//@ export oracle_uuid_deflect (input: *const c_char, emit: Emit, ctx: *mut c_void)
void oracle_uuid_deflect(const char *arg, oracle_emit_fn emit, void *ctx)
{
	oracle_api_command(uuid_deflect, arg, emit, ctx);
}

/* The arguments conference_api_main_real reads off its line, each as FIELD argv. */
//@ export oracle_conference_argv (input: *const c_char, emit: Emit, ctx: *mut c_void)
void oracle_conference_argv(const char *arg, oracle_emit_fn emit, void *ctx)
{
	char *lbuf;
	int argc, i;
	char *argv[25] = { 0 };

	oracle_begin(emit, ctx);
	lbuf = switch_strip_whitespace(arg);
	//@ block src/mod/applications/mod_conference/conference_api.c conference_api_main_real argc = switch_separate_string(lbuf, ' ', argv, (sizeof(argv) / sizeof(argv[0])));
	for (i = 0; i < argc; i++) {
		oracle_field("argv", argv[i]);
	}
	free(lbuf);
}
