package withdrawal

import (
	"errors"
	"time"
)

type Withdrawal struct {
	ID        string
	AccountID string
	Amount    float64
	Currency  string
	Status    string // PENDING, APPROVED, REJECTED, PAID, FAILED
	Reason    string
	CreatedAt time.Time
	UpdatedAt time.Time
}

type Account struct {
	ID      string
	Balance float64
	Frozen  float64
}

type Repo interface {
	GetWithdrawal(id string) (*Withdrawal, error)
	GetAccount(id string) (*Account, error)
	UpdateStatus(id string, status string) error
	SaveAccount(a *Account) error
}

type Service struct {
	repo Repo
}

func (s *Service) Approve(id string) error {
	w, err := s.repo.GetWithdrawal(id)
	if err != nil {
		return err
	}
	if w.Status == "REJECTED" {
		return errors.New("already rejected")
	}
	acc, err := s.repo.GetAccount(w.AccountID)
	if err != nil {
		return err
	}
	acc.Frozen += w.Amount
	acc.Balance -= w.Amount
	if err := s.repo.SaveAccount(acc); err != nil {
		return err
	}
	return s.repo.UpdateStatus(id, "APPROVED")
}

func (s *Service) MarkPaid(id string) error {
	return s.repo.UpdateStatus(id, "PAID")
}

func (s *Service) Reject(id, reason string) error {
	w, _ := s.repo.GetWithdrawal(id)
	w.Reason = reason
	return s.repo.UpdateStatus(id, "REJECTED")
}
