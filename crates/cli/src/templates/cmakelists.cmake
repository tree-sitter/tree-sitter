cmake_minimum_required(VERSION 3.18)

project(tree-sitter-KEBAB_PARSER_NAME
        VERSION "PARSER_VERSION"
        DESCRIPTION "PARSER_DESCRIPTION"
        HOMEPAGE_URL "PARSER_URL"
        LANGUAGES C)

option(BUILD_SHARED_LIBS "Build using shared libraries" ON)
option(TREE_SITTER_REUSE_ALLOCATOR "Reuse the library allocator" OFF)
option(TREE_SITTER_GENERATE "Regenerate the parser" OFF)

set(TREE_SITTER_ABI_VERSION ABI_VERSION_MAX CACHE STRING "Tree-sitter ABI version")
if(NOT ${TREE_SITTER_ABI_VERSION} MATCHES "^[0-9]+$")
    unset(TREE_SITTER_ABI_VERSION CACHE)
    message(FATAL_ERROR "TREE_SITTER_ABI_VERSION must be an integer")
endif()

include(GNUInstallDirs)

find_program(TREE_SITTER_CLI tree-sitter DOC "Tree-sitter CLI")

if(TREE_SITTER_GENERATE OR NOT EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/src/grammar.json OR
   NOT ${CMAKE_CURRENT_SOURCE_DIR}/src/grammar.json IS_NEWER_THAN ${CMAKE_CURRENT_SOURCE_DIR}/grammar.js)
    if(NOT TREE_SITTER_CLI)
        message(FATAL_ERROR "Could not find TREE_SITTER_CLI")
    endif()

    add_custom_command(OUTPUT ${CMAKE_CURRENT_SOURCE_DIR}/src/grammar.json
                       BYPRODUCTS ${CMAKE_CURRENT_SOURCE_DIR}/src/node-types.json
                       DEPENDS grammar.js
                       COMMAND ${TREE_SITTER_CLI} generate grammar.js --no-parser
                       WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
                       COMMENT "Generating grammar.json")

    set(TREE_SITTER_GENERATE ON)
else()
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS grammar.js)
endif()

if(TREE_SITTER_GENERATE OR NOT EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/src/parser.c OR
   NOT ${CMAKE_CURRENT_SOURCE_DIR}/src/parser.c IS_NEWER_THAN ${CMAKE_CURRENT_SOURCE_DIR}/src/grammar.json)
    if(NOT TREE_SITTER_CLI)
        message(FATAL_ERROR "Could not find TREE_SITTER_CLI")
    endif()

    add_custom_command(OUTPUT ${CMAKE_CURRENT_SOURCE_DIR}/src/parser.c
                       BYPRODUCTS ${CMAKE_CURRENT_SOURCE_DIR}/src/tree_sitter/parser.h
                                  ${CMAKE_CURRENT_SOURCE_DIR}/src/tree_sitter/alloc.h
                                  ${CMAKE_CURRENT_SOURCE_DIR}/src/tree_sitter/array.h
                       DEPENDS src/grammar.json
                       COMMAND ${TREE_SITTER_CLI} generate src/grammar.json --abi=${TREE_SITTER_ABI_VERSION}
                       WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
                       COMMENT "Generating parser.c")
else()
    set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS src/grammar.json)
endif()

add_library(tree-sitter-KEBAB_PARSER_NAME src/parser.c)
if(EXISTS ${CMAKE_CURRENT_SOURCE_DIR}/src/scanner.c)
  target_sources(tree-sitter-KEBAB_PARSER_NAME PRIVATE src/scanner.c)
endif()
target_include_directories(tree-sitter-KEBAB_PARSER_NAME
                           PRIVATE src
                           INTERFACE $<BUILD_INTERFACE:${CMAKE_CURRENT_SOURCE_DIR}/bindings/c>
                                     $<INSTALL_INTERFACE:${CMAKE_INSTALL_INCLUDEDIR}>)

target_compile_definitions(tree-sitter-KEBAB_PARSER_NAME PRIVATE
                           $<$<BOOL:${TREE_SITTER_REUSE_ALLOCATOR}>:TREE_SITTER_REUSE_ALLOCATOR>
                           $<$<CONFIG:Debug>:TREE_SITTER_DEBUG>)

set_target_properties(tree-sitter-KEBAB_PARSER_NAME
                      PROPERTIES
                      C_STANDARD 11
                      POSITION_INDEPENDENT_CODE ON
                      SOVERSION ${TREE_SITTER_ABI_VERSION}.${PROJECT_VERSION_MAJOR}
                      DEFINE_SYMBOL "")
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    target_link_options(tree-sitter-KEBAB_PARSER_NAME PRIVATE "LINKER:-z,relro,-z,now")
endif()

configure_file(bindings/c/tree-sitter-KEBAB_PARSER_NAME.pc.in
               tree-sitter-KEBAB_PARSER_NAME.pc @ONLY)

install(DIRECTORY bindings/c/tree_sitter
        DESTINATION ${CMAKE_INSTALL_INCLUDEDIR}
        FILES_MATCHING PATTERN "*.h")
install(FILES ${CMAKE_CURRENT_BINARY_DIR}/tree-sitter-KEBAB_PARSER_NAME.pc
        DESTINATION ${CMAKE_INSTALL_LIBDIR}/pkgconfig)
install(TARGETS tree-sitter-KEBAB_PARSER_NAME
        LIBRARY DESTINATION ${CMAKE_INSTALL_LIBDIR})

file(GLOB QUERIES queries/*.scm)
install(FILES ${QUERIES}
        DESTINATION ${CMAKE_INSTALL_DATADIR}/tree-sitter/queries/KEBAB_PARSER_NAME)

if(TREE_SITTER_CLI)
    add_custom_target(ts-test ${TREE_SITTER_CLI} test
                      WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
                      COMMENT "tree-sitter test")
endif()
