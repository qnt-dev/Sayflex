# whisper-rs-sys configures a disposable copy under Cargo's OUT_DIR.
# Label source locations before MSVC and nvcc expand __FILE__, including when
# GGML's error macros expand in a caller. The line number stays unchanged.
include_guard(DIRECTORY)

function(sayflex_label_whisper_sources)
    if(NOT DEFINED ENV{OUT_DIR} OR "$ENV{OUT_DIR}" STREQUAL "")
        message(FATAL_ERROR "SayFlex source labels require the private Cargo build directory")
    endif()
    get_filename_component(cargo_out "$ENV{OUT_DIR}" REALPATH)
    get_filename_component(cargo_out_name "${cargo_out}" NAME)
    get_filename_component(crate_build_dir "${cargo_out}" DIRECTORY)
    get_filename_component(crate_build_name "${crate_build_dir}" NAME)
    get_filename_component(whisper_source "${CMAKE_CURRENT_SOURCE_DIR}" REALPATH)
    get_filename_component(whisper_build "${CMAKE_BINARY_DIR}" REALPATH)
    if(NOT cargo_out_name STREQUAL "out"
            OR NOT crate_build_name MATCHES "^whisper-rs-sys-[0-9a-f]+$"
            OR NOT whisper_source STREQUAL "${cargo_out}/whisper.cpp"
            OR NOT whisper_build STREQUAL "${cargo_out}/build")
        message(FATAL_ERROR "Refusing to edit Whisper outside its private Cargo build copy")
    endif()

    file(GLOB_RECURSE native_files LIST_DIRECTORIES false RELATIVE "${whisper_source}"
        "${whisper_source}/src/*" "${whisper_source}/include/*"
        "${whisper_source}/ggml/src/*" "${whisper_source}/ggml/include/*")
    string(ASCII 239 187 191 utf8_bom)
    foreach(relative_path IN LISTS native_files)
        if(NOT relative_path MATCHES "\\.(c|cc|cpp|cxx|h|hh|hpp|hxx|cu|cuh)$")
            continue()
        endif()
        set(source_path "${whisper_source}/${relative_path}")
        get_filename_component(resolved_source "${source_path}" REALPATH)
        if(NOT resolved_source STREQUAL source_path OR relative_path MATCHES "[\"\r\n]")
            message(FATAL_ERROR "Unexpected source in the private Whisper build copy")
        endif()

        file(READ "${source_path}" source_text)
        set(bom "")
        string(SUBSTRING "${source_text}" 0 3 first_bytes)
        if(first_bytes STREQUAL utf8_bom)
            set(bom "${utf8_bom}")
            string(SUBSTRING "${source_text}" 3 -1 source_text)
        endif()
        set(label "#line 1 \"whisper.cpp/${relative_path}\"\n")
        string(FIND "${source_text}" "${label}" label_offset)
        if(label_offset EQUAL 0)
            continue()
        endif()
        set(temporary_path "${source_path}.sayflex-paths.tmp")
        if(EXISTS "${temporary_path}" OR IS_SYMLINK "${temporary_path}")
            message(FATAL_ERROR "Unexpected temporary file in the private Whisper build copy")
        endif()
        # CMake may normalize line endings in this private copy.
        file(WRITE "${temporary_path}" "${bom}${label}${source_text}")
        file(RENAME "${temporary_path}" "${source_path}")
    endforeach()
endfunction()

sayflex_label_whisper_sources()
