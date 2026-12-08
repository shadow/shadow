include_directories(${GLIB_INCLUDE_DIRS})
link_libraries(${GLIB_LIBRARIES})
add_executable(test-file test_file.c ../test_common.c)
add_linux_tests(BASENAME file COMMAND test-file)
add_shadow_tests(BASENAME file)

add_linux_tests(BASENAME file-io COMMAND ../../target/debug/test_file_io)
add_shadow_tests(BASENAME file-io)
