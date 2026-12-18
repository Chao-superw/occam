package billing

import (
	"encoding/json"
	"log"
	"net/http"
)

type Charge struct {
	ID     string
	Amount int
}

func HandleCharge(w http.ResponseWriter, r *http.Request) {
	var c Charge
	if err := json.NewDecoder(r.Body).Decode(&c); err != nil {
		http.Error(w, "bad request", 400)
		return
	}
	_ = settleCharge(&c)
}

func settleCharge(c *Charge) error {
	if c == nil || c.Amount == 0 {
		return nil
	}
	err := persistLedger(c)
	if err != nil {
		log.Println(err)
		return nil
	}
	return nil
}

func persistLedger(c *Charge) error {
	return nil
}
