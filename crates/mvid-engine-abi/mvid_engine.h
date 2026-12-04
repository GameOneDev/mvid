/*
 * mvid_engine.h - C ABI of the mvid video engine for Swimble.
 *
 * SPDX-License-Identifier: MIT
 *
 * The engine (swimble/libmvid_engine.dylib inside the mvid .mumble_plugin
 * bundle) runs mvid's video stack in-process when the mvid plugin is loaded
 * by Swimble. Stock Mumble never loads it: there the plugin talks to the
 * separate mvid companion app over its local IPC socket.
 *
 * Who calls what:
 *
 *   1. Swimble calls swimble_plugin_attach on the plugin (before mumble_init).
 *   2. mumble_init: the plugin starts its worker (the same IPC server the
 *      companion app connects to), dlopen()s the engine with
 *      RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE, checks mvid_engine_abi() and
 *      calls mvid_engine_start() with the launch URL the worker would have
 *      handed the companion app. The engine connects to that socket as "the
 *      app" (same authenticated IPC protocol, mvid-proto IPC_VERSION 1).
 *   3. Every SwimbleEvent the plugin receives goes to mvid_engine_on_host_event.
 *   4. mumble_shutdown: mvid_engine_stop(timeout), then the worker stops.
 *
 * Disabling and re-enabling the plugin repeats 1-4 on the same (never
 * unloaded) engine image, so start must work again after stop.
 *
 * Threading: start, on_host_event and stop are called on Swimble's
 * "swimble-plugin-main" thread, never concurrently. None of them may block on
 * a Swimble host/service call or on the network: start returns after
 * spawning the engine's own threads, on_host_event only queues, stop waits at
 * most timeout_ms.
 *
 * Versioning: MVID_ENGINE_ABI_VERSION packs major (high 16 bits) and minor
 * (low 16 bits). The plugin refuses an engine with a different major. Minor
 * versions only append fields to MvidEngineInit; read a field only when
 * init->struct_size covers it.
 */

#ifndef MVID_ENGINE_H
#define MVID_ENGINE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_MSC_VER)
#	define MVID_ENGINE_EXPORT __declspec(dllexport)
#elif defined(__GNUC__) || defined(__clang__)
#	define MVID_ENGINE_EXPORT __attribute__((visibility("default")))
#else
#	define MVID_ENGINE_EXPORT
#endif

#define MVID_ENGINE_ABI_MAJOR 1
#define MVID_ENGINE_ABI_MINOR 0
#define MVID_ENGINE_ABI_VERSION ((uint32_t) ((MVID_ENGINE_ABI_MAJOR << 16) | MVID_ENGINE_ABI_MINOR))

/* Status codes (int32_t). */
#define MVID_ENGINE_OK 0
/** Unknown init->abi major, or init->struct_size too small. */
#define MVID_ENGINE_ERR_ABI (-1)
/** A NULL or malformed argument (e.g. an unparsable launch URL). */
#define MVID_ENGINE_ERR_INVALID_ARG (-2)
/** start while running. */
#define MVID_ENGINE_ERR_RUNNING (-3)
/** The engine could not start (details in the host log). */
#define MVID_ENGINE_ERR_INTERNAL (-4)
/** stop: threads were still running at the timeout and were detached. */
#define MVID_ENGINE_ERR_TIMEOUT (-5)

/* From swimble_plugin.h (the engine includes it; the plugin passes these through). */
struct SwimbleHostV1;
struct SwimbleEvent;

/** Arguments of mvid_engine_start. Everything is borrowed for the call only,
 *  except `host`, which is valid for the life of the process. */
typedef struct MvidEngineInit {
	/** sizeof(MvidEngineInit) as compiled into the plugin. */
	uint32_t struct_size;
	/** MVID_ENGINE_ABI_VERSION the plugin was compiled against. */
	uint32_t abi;
	/**
	 * NUL-terminated mvid launch URL (mvid-proto LaunchTarget::to_url): the
	 * plugin worker's IPC endpoint and one-time token, exactly what the
	 * companion app would receive.
	 */
	const char *launch_url;
	/** The SwimbleHostV1 table the plugin got in swimble_plugin_attach. */
	const struct SwimbleHostV1 *host;
	/** PID of the host process (Swimble), left out of shared screen audio. */
	uint32_t host_pid;
	/** The Mumble plugin id (mumble_init's argument). */
	uint32_t plugin_id;
	/** NUL-terminated mvid-plugin version, e.g. "0.1.0". */
	const char *plugin_version;
} MvidEngineInit;

/** Return MVID_ENGINE_ABI_VERSION. Pure: no side effects, no allocation. */
MVID_ENGINE_EXPORT uint32_t mvid_engine_abi(void);

/** Start the engine asynchronously. MVID_ENGINE_OK once its threads run. */
MVID_ENGINE_EXPORT int32_t mvid_engine_start(const MvidEngineInit *init);

/** A Swimble event for the engine; `event` is valid only during the call. */
MVID_ENGINE_EXPORT void mvid_engine_on_host_event(const struct SwimbleEvent *event);

/**
 * Stop the engine, waiting at most timeout_ms: MVID_ENGINE_OK when it has
 * stopped, MVID_ENGINE_ERR_TIMEOUT when threads were left to finish on their
 * own (the image is never unloaded). Stop without start is MVID_ENGINE_OK.
 */
MVID_ENGINE_EXPORT int32_t mvid_engine_stop(uint32_t timeout_ms);

typedef uint32_t (*mvid_engine_abi_fn)(void);
typedef int32_t (*mvid_engine_start_fn)(const MvidEngineInit *init);
typedef void (*mvid_engine_on_host_event_fn)(const struct SwimbleEvent *event);
typedef int32_t (*mvid_engine_stop_fn)(uint32_t timeout_ms);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* MVID_ENGINE_H */
