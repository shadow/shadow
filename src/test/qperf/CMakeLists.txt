# ------------------------------------------------------------------------
# Helper Function: instantiate_template
# ------------------------------------------------------------------------
#   TEMPLATE   – path to the yaml template (relative to the source dir).
#   OUTPUT     – file name (relative to ${CMAKE_CURRENT_BINARY_DIR}) to write
#                the processed config.
#   VARS...    – list of "NAME=VALUE" entries; each `${NAME}` in the template
#                will be replaced by VALUE.
#
# Example:
#   instantiate_template(
#       ${CMAKE_SOURCE_DIR}/config/template.yaml
#       cfg_runA.yaml
#       BWDOWN=100Mbps   BWUP=100Mbps   LATENCY=10ms
#       PACKETLOSS=0.0   NUMBYTES=1048576
#   )
#
function(instantiate_template TEMPLATE OUTPUT)
    # --------------------------------------------------------------------
    # Verify the template exists.
    # --------------------------------------------------------------------
    if (NOT EXISTS "${CMAKE_CURRENT_SOURCE_DIR}/${TEMPLATE}")
        message(FATAL_ERROR "Template file '${CMAKE_CURRENT_SOURCE_DIR}/${TEMPLATE}' not found.")
    endif()

    # --------------------------------------------------------------------
    # Read the whole template file contents into a variable.
    # --------------------------------------------------------------------
    file(READ "${TEMPLATE}" _contents)

    # --------------------------------------------------------------------
    # Apply each NAME=VALUE replacement.
    # --------------------------------------------------------------------
    foreach(pair IN LISTS ARGN)
        string(FIND "${pair}" "=" _eq)
        if (_eq EQUAL -1)
            message(FATAL_ERROR "Bad variable definition '${pair}'. Use NAME=VALUE.")
        endif()

        # Get the value part of the key=value pair.
        string(SUBSTRING "${pair}" 0 ${_eq} _name)
        math(EXPR _val_start "${_eq}+1")
        string(SUBSTRING "${pair}" ${_val_start} -1 _value)

        # Replace the pattern ${NAME} with the supplied value.
        string(REGEX REPLACE "\\$\\{${_name}\\}" "${_value}" _contents "${_contents}")
    endforeach()

    # --------------------------------------------------------------------
    # Write the processed contents into the destination file.
    # --------------------------------------------------------------------
    file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/${OUTPUT}" "${_contents}")
endfunction()

# Instantiates the qperf template with the given params and adds a shadow test for it.
# Bandwidths are in Mbit, and latency is in ms.
function(add_qperf_test BW LATENCY BWTOL NUMBYTES CCALG NAME)
    math(EXPR RTT "${LATENCY} * 2")

    instantiate_template(
        perf.yaml.template
        ${NAME}.yaml
        "BWDOWN=\"${BW} Mbit\""
        "BWUP=\"${BW} Mbit\""
        "LATENCY=\"${LATENCY} ms\""
        "RTT=${RTT}"
        "NUMBYTES=${NUMBYTES}"
        "CCALG=${CCALG}"
    )

    # Note: below we set some initially wide tolerances on the expected
    # bandwidth and median RTT targets. We can and should tighten these as we
    # improve the simulator over time.
    add_shadow_tests(
        BASENAME ${NAME}
        SHADOW_CONFIG ${CMAKE_CURRENT_BINARY_DIR}/${NAME}.yaml
        ARGS
            --strace-logging-mode=off
            --parallelism 2
        LOGLEVEL info
        POST_CMD "${CMAKE_CURRENT_BINARY_DIR}/../../target/debug/qperf_check \
            --bw-down-mbps=${BW} \
            --bw-percent-tol=${BWTOL} \
            --rtt-min-ms=${RTT} \
            --rtt-min-ms-tol=2.0 \
            ${CMAKE_CURRENT_BINARY_DIR}/${NAME}-shadow.data/hosts/client/qperf-trace.sqlog \
            && \
            ${CMAKE_CURRENT_BINARY_DIR}/../../target/debug/qperf_check \
            --bw-down-mbps=${BW} \
            --bw-percent-tol=${BWTOL} \
            --rtt-min-ms=${RTT} \
            --rtt-min-ms-tol=2.0 \
            ${CMAKE_CURRENT_BINARY_DIR}/${NAME}-shadow.data/hosts/server/qperf-trace.sqlog
            "
        CONFIGURATIONS extra
        PROPERTIES
          TIMEOUT 300
          LABELS qperf
    )
endfunction()

# SHADOW_QPERF_TESTS tells us if the qperf bins are available, so only add the
# qperf tests to the extra build config if it is on.
if(SHADOW_QPERF_TESTS STREQUAL ON)
    # Test a single quic connection across a variety of network characteristics.

    # Because Cubic and Reno are loss-based congestion control algorithms, they
    # intentionally fill the bottleneck queue until a packet drops, cut the
    # congestion_window (0.7 for CUBIC, 0.5 for Reno), and then only grow back
    # once per RTT, requiring wider tolerances than BBR as RTT and BDP increase.

    # BBR
    add_qperf_test(1  10 15.0  5242880 bbr qperf_1mbit_10ms_bbr)
    add_qperf_test(1 100 15.0  5242880 bbr qperf_1mbit_100ms_bbr)
    add_qperf_test(1 300 15.0  5242880 bbr qperf_1mbit_300ms_bbr)

    add_qperf_test(10  10 15.0  5242880 bbr qperf_10mbit_10ms_bbr)
    add_qperf_test(10 100 15.0 10485760 bbr qperf_10mbit_100ms_bbr)
    add_qperf_test(10 300 15.0 20971520 bbr qperf_10mbit_300ms_bbr)

    # Cubic
    add_qperf_test(1  10 15.0 1048576 cubic qperf_1mbit_10ms_cubic)
    add_qperf_test(1 100 25.0 1048576 cubic qperf_1mbit_100ms_cubic)
    add_qperf_test(1 300 45.0 1048576 cubic qperf_1mbit_300ms_cubic)

    add_qperf_test(10  10 15.0 1048576 cubic qperf_10mbit_10ms_cubic)
    add_qperf_test(10 100 20.0 2097152 cubic qperf_10mbit_100ms_cubic)
    add_qperf_test(10 300 30.0 3145728 cubic qperf_10mbit_300ms_cubic)

    # Reno
    # Note: these tolerances of 10% are low because shadow does not
    # drop packets when not using a CoDel queue on the upstream side.
    # They may later need to be increased in the new router model.
    add_qperf_test(1  10 10.0 1048576 reno qperf_1mbit_10ms_reno)
    add_qperf_test(1 100 10.0 1048576 reno qperf_1mbit_100ms_reno)
    add_qperf_test(1 300 10.0 1048576 reno qperf_1mbit_300ms_reno)

    add_qperf_test(10  10 10.0 1048576 reno qperf_10mbit_10ms_reno)
    add_qperf_test(10 100 10.0 2097152 reno qperf_10mbit_100ms_reno)
    add_qperf_test(10 300 10.0 3145728 reno qperf_10mbit_300ms_reno)
endif()
