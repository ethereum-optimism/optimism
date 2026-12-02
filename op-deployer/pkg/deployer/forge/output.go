package forge

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"strings"

	"github.com/ethereum/go-ethereum/common/hexutil"
)

// ScriptRun is the result of a script run.
type ScriptRun struct {
	// Returned is the ABI-encoded return data of the script function.
	Returned []byte
	// Logs are the script's console logs.
	Logs []string
	// Transactions are the transactions that the script would send. It is nil for a --broadcast run:
	// forge sent them.
	Transactions []Transaction
}

// resultLine is the first line that forge script --json prints: the outcome of the script's
// execution, also of one that reverted. A run that fails before the script executes prints only the
// failure, which decodes as a resultLine without success.
type resultLine struct {
	Success      bool               `json:"success"`
	Logs         []string           `json:"logs"`
	Returned     *hexutil.Bytes     `json:"returned"`
	Transactions *[]json.RawMessage `json:"broadcastable_transactions"`
}

func parseResultLine(line []byte) (resultLine, error) {
	var result resultLine
	if err := json.Unmarshal(line, &result); err != nil {
		return resultLine{}, fmt.Errorf("invalid forge script result %.300q: %w", line, err)
	}
	return result, nil
}

// scriptRun returns the result of a script that succeeded. It refuses a line without the return
// data or the transaction list, so that a forge that drops one does not pass for a script that
// returns or sends nothing. The transactions of a broadcast run are left out.
func (r resultLine) scriptRun(broadcast bool) (ScriptRun, error) {
	switch {
	case !r.Success:
		return ScriptRun{}, errors.New("forge script result does not report success")
	case r.Returned == nil:
		return ScriptRun{}, errors.New("forge script result has no returned")
	case r.Transactions == nil:
		return ScriptRun{}, errors.New("forge script result has no broadcastable_transactions")
	}
	run := ScriptRun{Returned: *r.Returned, Logs: r.Logs}
	if broadcast {
		return run, nil
	}
	run.Transactions = make([]Transaction, 0, len(*r.Transactions))
	for i, raw := range *r.Transactions {
		tx, err := decodeTransaction(raw)
		if err != nil {
			return ScriptRun{}, fmt.Errorf("invalid forge transaction %d: %w", i, err)
		}
		run.Transactions = append(run.Transactions, tx)
	}
	return run, nil
}

// Codes of a scriptFailure.
const (
	codeCompilerStale = "compiler.stale"
	codeScriptRevert  = "script.revert"
)

// scriptFailure is why a forge script --json run failed: the errors of the last line that it prints.
type scriptFailure struct {
	// Code classifies the failure, such as script.revert or rpc.transport.
	Code    string
	Message string
	// StaleFiles are the sources that need compiling, of a compiler.stale failure.
	StaleFiles []string
}

// parseScriptFailure returns the failure that forge reported, if stdout ends with one.
func parseScriptFailure(stdout []byte) (scriptFailure, bool) {
	stdout = bytes.TrimSpace(stdout)
	line := stdout[bytes.LastIndexByte(stdout, '\n')+1:]
	var envelope struct {
		Errors []struct {
			Code    string `json:"code"`
			Message string `json:"message"`
			Details struct {
				Files []string `json:"files"`
			} `json:"details"`
		} `json:"errors"`
	}
	if err := json.Unmarshal(line, &envelope); err != nil || len(envelope.Errors) == 0 || envelope.Errors[0].Code == "" {
		return scriptFailure{}, false
	}
	messages := make([]string, 0, len(envelope.Errors))
	for _, e := range envelope.Errors {
		messages = append(messages, e.Message)
	}
	first := envelope.Errors[0]
	return scriptFailure{Code: first.Code, Message: strings.Join(messages, "; "), StaleFiles: first.Details.Files}, true
}
