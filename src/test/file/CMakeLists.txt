include_directories(${GLIB_INCLUDE_DIRS})
link_libraries(${GLIB_LIBRARIES})
add_executable(test-file test_file.c ../test_common.c)
# for the generated header "lib/linux-api/linux-api.h"
add_dependencies(test-file rust-workspace-project)
add_linux_tests(BASENAME file COMMAND test-file)
add_shadow_tests(BASENAME file)
