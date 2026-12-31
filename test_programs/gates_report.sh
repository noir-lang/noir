#!/usr/bin/env bash
set -e

BACKEND=${BACKEND:-bb}

# These tests are incompatible with gas reporting
excluded_dirs=(
    "workspace"
    "workspace_default_member"
    # UltraCircuitBuilder (standalone Noir application) does not support CallData/ReturnData block constraints. Use MegaCircuitBuilder (Aztec app) or fall back to RAM and ROM operations.
    "databus"
    "databus_composite_calldata"
    "databus_two_calldata"
    "databus_two_calldata_simple"
    "regression_claude_1124"
    # For circuits which use #[fold]: circuit_buf_to_acir_format: expected single function in ACIR program
    "fold_2_to_17"
    "fold_after_inlined_calls"
    "fold_array_ownership"
    "fold_basic"
    "fold_basic_nested_call"
    "fold_call_witness_condition"
    "fold_complex_outputs"
    "fold_distinct_return"
    "fold_fibonacci"
    "fold_numeric_generic_poseidon"
    "fold_out_of_order_calls"
    "fold_unreachable_call"
    "regression_7143"
    "regression_7612"
    # The pinned `bb` does not yet support the AES256Encrypt black box function.
    "aes128_and_aes256"
    "aes256_constant_key"
    "aes256_encrypt"
    "aes256_in_inactive_branch"
    "aes256_multiple_blocks"
)

current_dir=$(pwd)
artifacts_path="$current_dir/acir_artifacts"
test_dirs=$(ls $artifacts_path)

echo "{\"programs\": [" > gates_report.json

# Bound for checking where to place last parentheses
NUM_ARTIFACTS=$(ls -1q "$artifacts_path" | wc -l)

ITER="1"
for pathname in $test_dirs; do
    ARTIFACT_NAME=$(basename "$pathname")
    if [[ " ${excluded_dirs[@]} " =~ "$ARTIFACT_NAME" ]]; then
        ITER=$(( $ITER + 1 ))
        continue
    fi
    echo $ARTIFACT_NAME

    GATES_INFO=$($BACKEND gates -b "$artifacts_path/$ARTIFACT_NAME/target/program.json")
    MAIN_FUNCTION_INFO=$(echo $GATES_INFO | jq -r ".functions[0] | {package_name: "\"$ARTIFACT_NAME\"", functions: [{name: \"main\", acir_opcodes, opcodes: .acir_opcodes, circuit_size}], unconstrained_functions: []}")
    echo -n $MAIN_FUNCTION_INFO >> gates_report.json

    if (($ITER == $NUM_ARTIFACTS)); then
        echo "" >> gates_report.json
    else
        echo "," >> gates_report.json
    fi

    ITER=$(( $ITER + 1 ))
done

echo "]}" >> gates_report.json
